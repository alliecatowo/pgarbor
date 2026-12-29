//! Ported from PostgreSQL's `src/backend/optimizer/plan/createplan.c` under the PostgreSQL License (THIRD_PARTY_NOTICES.md).
//!
//! From the chosen path to plan nodes. Every node has the columns of its own rel: those of members are the columns of the
//! member's table, and an append brings them into the terms of the rel that the members belong to.
use std::rc::Rc;

use pgarbor_catalog::index_am::default_opclass;
use pgarbor_catalog::model::IndexMethod;
use pgarbor_common::{Oid, PgError, Result, FIRST_NORMAL_OID};
use pgarbor_sql::ir::{BoundExpr, CastExpr, CoercionForm, ExprKind, OpRef};
use pgarbor_sql::predicate::strip_relabel;
use pgarbor_types::cast::lookup::{is_binary_coercible, plan_cast};
use pgarbor_types::cast::CastContext;
use pgarbor_types::compare::{has_equality_key, is_orderable};
use pgarbor_types::join_key::join_key_type;
use pgarbor_types::{TypeEnv, TypeId};

use super::initsplan::{Clause, Problem, UniqueBy};
use super::pathnodes::{AppendInfo, HashPath, JoinPath, JoinType, MergePath, Path, PathKey, PathNode, PlannerInfo, RelId, ScanPath, Scanned, UniqueMethod};
use super::pathkeys::pathkeys_contained_in;
use super::relids::Relids;
use crate::context::{Below, PlannerState};
use crate::partprune::PruneTree;
use crate::plan::{
    AggStrategy, AggregateNode, AppendNode, DistinctNode, DistinctStrategy, Estimate, FilterNode, GatherNode, HashJoinNode, LimitNode, MaterializeNode, MemoizeNode,
    MergeJoinNode, MergeKey, NestedLoopNode, NodeKind, OutCol, PlanNode, ProjectNode, Prop, PropValue, ResultNode, SortKeySpec, SortNode,
};
use crate::pushdown::is_volatile;
use crate::wanted::Wanted;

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

fn estimate(path: &Path) -> Estimate {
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
    fn create_plan_recurse(&mut self, st: &mut PlannerState, best_path: &Path) -> Result<PlanNode> {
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
    fn sort_specs(&mut self, st: &PlannerState, pathkeys: &[PathKey], relids: Relids) -> Result<Vec<SortKeySpec>> {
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

    fn make_sort_from_pathkeys_opt(&mut self, st: &PlannerState, input: PlanNode, path: &Path, pathkeys: &[PathKey], limit_tuples: f64, materialize_keys: bool) -> Result<(PlanNode, bool)> {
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
    fn ensure_sort_keys_in_input(&self, st: &PlannerState, input: PlanNode, keys: &[SortKeySpec]) -> (PlanNode, bool) {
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

    /// PG `create_unique_plan`.
    fn create_unique_plan(&mut self, st: &mut PlannerState, mut input: PlanNode, by: &UniqueBy, how: UniqueMethod, best_path: &Path) -> Result<PlanNode> {
        let mut exprs = Vec::with_capacity(by.exprs.len());
        for e in &by.exprs {
            exprs.push(self.p.in_view(e)?);
        }
        match how {
            UniqueMethod::Noop => Ok(input),
            // The columns a key only renames the type of are returned as they are (PG's plan does), as what is above
            // can read them. Columns inside another expression are kept by the other way of doing this.
            UniqueMethod::Hash if exprs.iter().all(|e| matches!(renamed_column(st, e.clone()).kind, ExprKind::Column(_))) => {
                let mut group_keys: Vec<BoundExpr> = Vec::new();
                let mut key_raws: Vec<BoundExpr> = Vec::new();
                for (raw, e) in by.exprs.iter().zip(exprs.into_iter()) {
                    let key = renamed_column(st, e);
                    if !group_keys.contains(&key) {
                        group_keys.push(key);
                        key_raws.push(raw.clone());
                    }
                }
                // `by.same` expressions are equivalent to an existing `group_key` (or constant) in the same
                // equivalence class: project them from a hidden `Project` above `HashAggregate` instead of adding
                // redundant (or compound) entries to `Group Key`. Fall back to `group_keys` if no provably equal
                // same-type deterministic representative exists.
                let mut extra_same: Vec<(BoundExpr, BoundExpr, OutCol)> = Vec::new();
                for raw in &by.same {
                    let same_view = self.p.in_view(raw)?;
                    let same_var = renamed_column(st, same_view);
                    if group_keys.contains(&same_var) || extra_same.iter().any(|(_, v, _)| v == &same_var) {
                        continue;
                    }
                    let same_out = name_of(&input, &same_var);
                    let deterministic = |coll: Oid| {
                        coll == 0 || st.ctx.env.collation_info(coll).is_none_or(|c| c.deterministic)
                    };
                    let mut rep: Option<BoundExpr> = None;
                    let same_bare = strip_relabel(raw);
                    for (_, class) in self.p.classes.each() {
                        if !deterministic(class.collation) {
                            continue;
                        }
                        if !class.members.iter().any(|m| strip_relabel(&m.expr) == same_bare) {
                            continue;
                        }
                        if let Some((idx, _)) = key_raws.iter().enumerate().find(|(i, kr)| {
                            group_keys[*i].ty == same_var.ty
                                && class.members.iter().any(|m| strip_relabel(&m.expr) == strip_relabel(kr))
                        }) {
                            rep = Some(group_keys[idx].clone());
                            break;
                        }
                        if let Some(m) = class.members.iter().find(|m| {
                            m.constant
                                && m.domain == 0
                                && matches!(m.expr.kind, ExprKind::Const(_))
                                && !m.expr.is_null_const()
                                && m.expr.ty == same_var.ty
                        }) {
                            rep = Some(m.expr.clone());
                            break;
                        }
                    }
                    match rep {
                        Some(proj_expr) => extra_same.push((proj_expr, same_var, same_out)),
                        None => {
                            group_keys.push(same_var);
                            key_raws.push(raw.clone());
                        }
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
                    expected_groups: vec![best_path.rows],
                    having: None,
                };
                let mut node = st.new_node(NodeKind::Aggregate(Box::new(kind)), out);
                (node.vars, node.est) = (vars, estimate(best_path));
                if extra_same.is_empty() {
                    Ok(node)
                } else {
                    let mut proj_exprs = node.vars.clone();
                    let mut proj_vars = node.vars.clone();
                    let mut proj_out = node.out.clone();
                    for (pe, ve, oc) in extra_same {
                        proj_exprs.push(pe);
                        proj_vars.push(ve);
                        proj_out.push(oc);
                    }
                    let est = node.est;
                    let mut proj = st.new_node(NodeKind::Project(Box::new(ProjectNode::new(node, proj_exprs))), proj_out);
                    (proj.vars, proj.est) = (proj_vars, est);
                    Ok(proj)
                }
            }
            // The columns below an expression are those of some row with that value, as conditions above may read them.
            UniqueMethod::Hash | UniqueMethod::Sort => {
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
                let strategy = if how == UniqueMethod::Hash { DistinctStrategy::Hashed } else { DistinctStrategy::Sorted };
                if strategy == DistinctStrategy::Sorted {
                    let est = input.est;
                    let (_, cost) = self.cost_sort(st, 0, est.total_cost, est.rows, f64::from(est.width), -1.0);
                    input = sorted(st, input, exprs.iter().map(spec).collect(), 0, Estimate { startup_cost: cost.startup, total_cost: cost.total, ..est });
                }
                Ok(over(st, input, estimate(best_path), |input| NodeKind::Distinct(Box::new(DistinctNode { strategy, input, key_slots, collations }))))
            }
        }
    }

    /// Record PG `joinrel->reltarget->exprs` column order for `EXPLAIN (VERBOSE)` output ordering.
    fn note_join_target_order(&self, st: &mut PlannerState, best_path: &Path) {
        if st.ctx.options.for_explain && st.ctx.options.verbose {
            let order = &self.rels[best_path.parent].target_order;
            if !order.is_empty() {
                let rts: Vec<u32> = best_path.relids.and(self.p.base).iter().collect();
                st.join_target_orders.entry((self.p.level, rts)).or_insert_with(|| order.clone());
            }
        }
    }

    /// `extract_actual_join_clauses`: the conditions that decide about partners, and those on the joined rows, but for the
    /// `keys` of the join.
    fn split(&self, join: &JoinPath, joinrel: Relids, keys: &[usize]) -> Result<(Vec<BoundExpr>, Vec<BoundExpr>)> {
        self.split_with_vars(join, joinrel, keys, &[], None)
    }

    /// Find an earlier plain-Var EC member in `ec_id` of the same type that is actually present in
    /// `side_vars` (matching PG `generate_join_implied_equalities_normal` when an earlier member
    /// from a uniqueified semijoin RHS survives into the join input, e.g. `join:9273`).
    fn earlier_ec_member(&self, ec_id: usize, arg: &BoundExpr, side_relids: Relids, side_vars: &[BoundExpr]) -> Option<BoundExpr> {
        let bare = strip_relabel(arg);
        let ExprKind::Column(c) = &bare.kind else { return None };
        let rt = super::relids::NullSets::entry(c.rt_index);
        if self.p.computed(rt, c.attnum).is_some() {
            return None;
        }
        let class = self.p.classes.get(ec_id);
        let cur_idx = class.members.iter().position(|m| {
            !m.constant && m.ty == arg.ty.oid && strip_relabel(&m.expr) == bare
        })?;
        for m in &class.members[..cur_idx] {
            if m.constant
                || m.ty != arg.ty.oid
                || !m.relids.within(side_relids)
                || !m.relids.and(self.p.outer).is_empty()
            {
                continue;
            }
            let Ok(plain) = self.p.plain(&m.expr) else { continue };
            let bare_m = strip_relabel(&plain);
            let ExprKind::Column(mc) = &bare_m.kind else { continue };
            if self.p.computed(mc.rt_index, mc.attnum).is_some() {
                continue;
            }
            if side_vars.iter().any(|v| strip_relabel(v) == bare_m) {
                return Some(plain);
            }
        }
        None
    }

    fn split_with_vars(
        &self,
        join: &JoinPath,
        joinrel: Relids,
        keys: &[usize],
        outer_vars: &[BoundExpr],
        side_vars: Option<(&[BoundExpr], &[BoundExpr])>,
    ) -> Result<(Vec<BoundExpr>, Vec<BoundExpr>)> {
        let (mut joinclauses, mut otherclauses) = (Vec::new(), Vec::new());
        // One with only a part of its members here has the others as outer rows.
        // A PHV already placed into `outer_vars` (e.g. as a NestLoopParam) can be referenced directly.
        let there = |c: &super::placeholder::Computed| {
            !c.at.meets(joinrel)
                || c.at.within(join.outer.relids)
                || c.at.within(join.inner.relids)
                || outer_vars.iter().any(|v| matches!(&v.kind, ExprKind::Column(col) if col.levels_up == 0 && col.rt_index == c.entry && col.attnum == c.attnum))
        };
        for id in join.joinrestrictinfo.iter().filter(|id| !keys.contains(id)) {
            let c = &self.p.clauses[*id];
            let mut e = self.p.spread(&c.expr, &there)?;
            e = if self.p.view.is_some() { self.p.in_view(&e)? } else { e };
            if let (Some(ec_id), Some((ovars, ivars))) = (c.made_for, side_vars)
                && c.hashes
                && let ExprKind::Op(ref mut op_expr) = e.kind
                && op_expr.args.len() == 2
            {
                for arg in &mut op_expr.args {
                    let arg_relids = self.p.relids(arg);
                    if arg_relids.within(join.outer.relids) {
                        if let Some(better) = self.earlier_ec_member(ec_id, arg, join.outer.relids, ovars) {
                            *arg = better;
                        }
                    } else if arg_relids.within(join.inner.relids) {
                        if let Some(better) = self.earlier_ec_member(ec_id, arg, join.inner.relids, ivars) {
                            *arg = better;
                        }
                    }
                }
            }
            if matches!(&e.kind, ExprKind::Const(pgarbor_types::Datum::Bool(true))) {
                continue;
            }
            let to = if join.jointype.is_outer_join() && c.filters_in(joinrel) { &mut otherclauses } else { &mut joinclauses };
            // PG keeps `has_clone` / `is_clone` copies of postponed OJ quals (`join:6369`).
            if is_volatile(&e) || c.has_clone || c.is_clone || !to.contains(&e) {
                to.push(e);
            }
        }
        Ok((joinclauses, otherclauses))
    }

    /// The columns an antijoin made of a left join gives as NULL above it: those of the side that has no partner. An
    /// antijoin written as `NOT EXISTS` has none that are read.
    fn padding(&self, join: &JoinPath, joinrel: Relids, outer: &PlanNode, inner: &PlanNode) -> Option<(Vec<BoundExpr>, Vec<OutCol>)> {
        let (kept, gone, node) = match join.jointype {
            JoinType::Anti => (&join.outer, &join.inner, inner),
            JoinType::RightAnti => (&join.inner, &join.outer, outer),
            _ => return None,
        };
        self.p.from_left_join(joinrel, kept.relids, gone.relids).then(|| (node.vars.clone(), node.out.clone()))
    }

    #[allow(clippy::type_complexity)]
    fn finish(&self, st: &PlannerState, kind: NodeKind, layout: (Vec<BoundExpr>, Vec<OutCol>), padding: Option<(Vec<BoundExpr>, Vec<OutCol>)>, above: Vec<BoundExpr>, best_path: &Path) -> PlanNode {
        let mut node = st.new_node(kind, layout.1);
        (node.vars, node.est) = (layout.0, estimate(best_path));
        self.finish_node(st, node, padding, above)
    }

    #[allow(clippy::type_complexity)]
    fn finish_node(&self, st: &PlannerState, mut node: PlanNode, padding: Option<(Vec<BoundExpr>, Vec<OutCol>)>, above: Vec<BoundExpr>) -> PlanNode {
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
        let est = node.est;
        over(st, node, est, |input| NodeKind::Filter(Box::new(FilterNode { input, predicate, gate: false })))
    }

    /// The plans of both sides. What a `Gather` has to know of a join is what it has to know of the outer side, and of the
    /// inner side too if that is shared.
    fn sides(&mut self, st: &mut PlannerState, join: &JoinPath, shared: bool) -> Result<(PlanNode, PlanNode)> {
        let outer = self.create_plan_recurse(st, &join.outer)?;
        let mut below = std::mem::take(&mut st.below);
        let inner = self.create_plan_recurse(st, &join.inner)?;
        if shared {
            let mut scans = Vec::new();
            outer.driving_scans(&mut scans);
            below.serial.extend(st.below.serial.iter().map(|at| at + scans.len()));
            below.append_aware |= st.below.append_aware;
        }
        st.below = below;
        Ok((outer, inner))
    }

    /// PG `create_nestloop_plan`.
    fn create_nestloop_plan(&mut self, st: &mut PlannerState, join: &JoinPath, best_path: &Path) -> Result<PlanNode> {
        self.note_join_target_order(st, best_path);
        let (mut outer, mut inner) = self.sides(st, join, false)?;
        super::allpaths::simplify_never_null_gates(&self.p, &mut inner);
        // PG `replace_nestloop_params`, `identify_current_nestloop_params`.
        let (mut params, mut parts) = (Vec::new(), Vec::new());
        if join.inner.required_outer.meets(join.outer.relids) {
            let mut rels = self.p.rts_of(join.outer.relids);
            // The rest of what a value is computed from can be the outer rows of a loop around this one.
            parts = self.p.computed_between(join.outer.relids, best_path.required_outer);
            rels.extend(parts.iter().map(|c| c.entry));
            // Compound outer expressions whose base columns are not individually projected by `outer`
            // (e.g. an EC expression projected from `HashAggregate`) must be passed as whole parameters.
            let outer_exprs: Vec<BoundExpr> = outer
                .vars
                .iter()
                .filter(|v| !matches!(v.kind, ExprKind::Column(_) | ExprKind::Const(_)))
                .filter(|v| {
                    let mut cols = Vec::new();
                    v.collect_columns(0, &mut cols);
                    !cols.is_empty()
                        && cols.iter().any(|c| {
                            !outer.vars.iter().any(|ov| {
                                matches!(&ov.kind, ExprKind::Column(oc) if oc.levels_up == 0 && oc.rt_index == c.rt_index && oc.attnum == c.attnum)
                            })
                        })
                })
                .cloned()
                .collect();
            crate::join::rewrite_nestloop_params(st, &mut inner, 0, self.p.level, &rels, &outer_exprs, &mut params)?;
        }
        // PG `createplan.c:4489-4543`: nestloop parameter PHVs that are not already in `outer`'s
        // targetlist must be added to `outer` (inserting a visible `Result` over non-projecting
        // nodes like `Append`).
        let there = |c: &super::placeholder::Computed| !parts.iter().any(|p| (p.entry, p.attnum) == (c.entry, c.attnum));
        let mut missing_phvs: Vec<(BoundExpr, BoundExpr, pgarbor_types::TypeId)> = Vec::new();
        let mut inner_params = Vec::with_capacity(params.len());
        for (expr, ty) in params {
            let e = match &expr.kind {
                ExprKind::Column(c) => {
                    let mapped = match parts.iter().find(|p| (p.entry, p.attnum) == (c.rt_index, c.attnum)) {
                        Some(p) => {
                            let col = BoundExpr::new(ExprKind::Column(*c), ty).collated(p.expr.collation);
                            if !outer.vars.contains(&col) && !missing_phvs.iter().any(|(mc, _, _)| *mc == col) {
                                let rhs = self.p.spread(&p.expr, &there)?;
                                let rhs = if self.p.view.is_some() { self.p.in_view(&rhs)? } else { rhs };
                                missing_phvs.push((col.clone(), rhs, p.expr.ty));
                            }
                            col
                        }
                        None => BoundExpr::new(ExprKind::Column(*c), ty),
                    };
                    match &self.p.view {
                        Some((_, child)) => child.adjust(mapped)?,
                        None => mapped,
                    }
                }
                _ => expr,
            };
            inner_params.push(e);
        }
        let mut missing_phv_cols: Vec<BoundExpr> = Vec::new();
        if !missing_phvs.is_empty() {
            let (mut vars, mut out, mut exprs) = (outer.vars.clone(), outer.out.clone(), outer.vars.clone());
            for (col, rhs, ty) in missing_phvs {
                missing_phv_cols.push(col.clone());
                vars.push(col);
                exprs.push(rhs);
                out.push(OutCol { name: "?column?".into(), ty });
            }
            let est = outer.est;
            let ordering = outer.ordering.clone();
            let mut pnode = ProjectNode::new(outer, exprs);
            pnode.keep_input = true;
            if matches!(&pnode.input.kind, NodeKind::Append(_)) {
                pnode.shown = Some(crate::plan::ShownProject::Result);
            }
            let mut wrapped = st.new_node(NodeKind::Project(Box::new(pnode)), out);
            (wrapped.vars, wrapped.est, wrapped.ordering) = (vars, est, ordering);
            outer = wrapped;
        }
        self.note_join_target_order(st, best_path);
        let (own, above) = self.split_with_vars(join, best_path.relids, &[], &outer.vars, Some((&outer.vars, &inner.vars)))?;
        let join_type = join.jointype.executed();
        let layout = crate::join::join_layout(&outer, &inner, join_type);
        let (gates, own): (Vec<BoundExpr>, Vec<BoundExpr>) = if join.jointype == JoinType::Inner {
            own.into_iter().partition(|q| crate::gating::is_gate(q) || crate::gating::is_initplan_gate(&st.subplans, q))
        } else {
            (Vec::new(), own)
        };
        let qual = crate::qual_order::filter(st, own);
        let padding = self.padding(join, best_path.relids, &outer, &inner);
        let kind = NestedLoopNode { join_type, inner_unique: join.inner_unique, outer, inner, qual, inner_params };
        let mut node = self.finish(st, NodeKind::NestedLoop(Box::new(kind)), layout, padding, above, best_path);
        // Strip NestLoopParam-only PHVs from the NestedLoop's output; they were added to `outer`
        // solely for `inner`'s params and are not computed at `joinrel` yet (PG `createplan.c:4489`).
        if !missing_phv_cols.is_empty() {
            let keep: Vec<usize> = node
                .vars
                .iter()
                .enumerate()
                .filter(|(_, v)| !missing_phv_cols.contains(v))
                .map(|(i, _)| i)
                .collect();
            if keep.len() < node.vars.len() {
                let vars: Vec<BoundExpr> = keep.iter().map(|&i| node.vars[i].clone()).collect();
                let out: Vec<OutCol> = keep.iter().map(|&i| node.out[i].clone()).collect();
                let exprs: Vec<BoundExpr> = keep.iter().map(|&i| BoundExpr::input_ref(i as u32, node.out[i].ty)).collect();
                let est = node.est;
                let ordering = node.ordering.clone();
                let mut proj = st.new_node(NodeKind::Project(Box::new(ProjectNode::new(node, exprs))), out);
                (proj.vars, proj.est, proj.ordering) = (vars, est, ordering);
                node = proj;
            }
        }
        if let Some(predicate) = crate::qual_order::filter(st, gates) {
            let (out, vars, est) = (node.out.clone(), node.vars.clone(), node.est);
            let mut gated = st.new_node(NodeKind::Filter(Box::new(FilterNode { input: node, predicate, gate: true })), out);
            (gated.vars, gated.est) = (vars, est);
            node = gated;
        }
        Ok(node)
    }

    /// PG `get_switched_clauses`: the operands of the keys, those of the outer side first, with the operator for this order.
    #[allow(clippy::type_complexity)]
    fn get_switched_clauses(&mut self, st: &PlannerState, join: &JoinPath, keys: &[usize], wrap_collate: bool) -> Result<(Vec<BoundExpr>, Vec<BoundExpr>, Vec<OpRef>)> {
        let (mut outer, mut inner, mut ops) = (Vec::new(), Vec::new(), Vec::new());
        for c in keys {
            let clause = self.p.clauses[*c].clone();
            let ExprKind::Op(o) = &clause.expr.kind else { continue };
            let Some((a, b)) = clause.operands() else { continue };
            let swapped = clause.sides(join.outer.relids, join.inner.relids) == Some(false);
            let (a, b) = if swapped { (b, a) } else { (a, b) };
            // The operator's collation wraps the operand: an operand that has a collation of its own keeps it.
            // HashJoin carries the comparison collation on `eq_ops` (`node_hashjoin.rs`), so outer joins
            // leave bare operands unwrapped to avoid spurious `::text` relabels in EXPLAIN `Hash Cond`.
            let (mut a, mut b) = (self.p.in_view(a)?, self.p.in_view(b)?);
            // If `a` and `b` only share a key type via a binary-coercible user alias cast, wrap the alias
            // operand in an implicit cast so the executor sees matching key types while EXPLAIN strips it.
            if join_key_type(a.ty, b.ty).is_none()
                && let Some(target) = common_key_type(st, a.ty, b.ty)
            {
                let relabel = |e: BoundExpr| -> Result<BoundExpr> {
                    if e.ty.oid == target.oid {
                        return Ok(e);
                    }
                    let plan = plan_cast(st.ctx.env, e.ty, target, CastContext::Explicit)?;
                    Ok(BoundExpr { collation: e.collation, ..BoundExpr::new(ExprKind::Cast(Box::new(CastExpr { arg: e, plan, form: CoercionForm::Implicit })), target) })
                };
                a = relabel(a)?;
                b = relabel(b)?;
            }
            let wrap = |e: BoundExpr| if wrap_collate { crate::join::sort_key(&e, o.op.collation) } else { e };
            outer.push(wrap(a));
            inner.push(wrap(b));
            let commuted = if swapped { self.p.ops.facts(st, o.op.op).map(|f| f.commutator).filter(|c| *c != o.op.op) } else { None };
            ops.push(commuted.and_then(|c| crate::index::op_ref(st.ctx.env, c, o.op.collation)).unwrap_or_else(|| o.op.clone()));
        }
        Ok((outer, inner, ops))
    }

    /// PG `create_hashjoin_plan`.
    fn create_hashjoin_plan(&mut self, st: &mut PlannerState, hash: &HashPath, best_path: &Path) -> Result<PlanNode> {
        let join = &hash.join;
        self.note_join_target_order(st, best_path);
        let (outer, inner) = self.sides(st, join, best_path.parallel_aware)?;
        let (own, above) = self.split(join, best_path.relids, &hash.hashclauses)?;
        let wrap_collate = !join.jointype.plain().is_outer_join();
        let (outer_keys, inner_keys, eq_ops) = self.get_switched_clauses(st, join, &hash.hashclauses, wrap_collate)?;
        let join_type = join.jointype.executed();
        let layout = crate::join::join_layout(&outer, &inner, join_type);
        let qual = crate::qual_order::filter(st, own);
        let padding = self.padding(join, best_path.relids, &outer, &inner);
        let kind = HashJoinNode { join_type, inner_unique: join.inner_unique, outer, inner, outer_keys, inner_keys, eq_ops, qual, parallel: best_path.parallel_aware };
        Ok(self.finish(st, NodeKind::HashJoin(Box::new(kind)), layout, padding, above, best_path))
    }

    /// PG `create_mergejoin_plan`.
    fn create_mergejoin_plan(&mut self, st: &mut PlannerState, merge: &MergePath, best_path: &Path) -> Result<PlanNode> {
        let join = &merge.join;
        self.note_join_target_order(st, best_path);
        let (mut outer, mut inner) = self.sides(st, join, false)?;
        let (own, above) = self.split(join, best_path.relids, &merge.mergeclauses)?;
        let (outer_keys, inner_keys, _) = self.get_switched_clauses(st, join, &merge.mergeclauses, true)?;
        let (orig_outer_len, orig_inner_len) = (outer.vars.len(), inner.vars.len());
        let mut added_resjunk = false;
        if !merge.outersortkeys.is_empty() {
            outer = if st.ctx.options.enable_incremental_sort && merge.outer_presorted_keys > 0 {
                let sort = self.create_incremental_sort_path(st, &join.outer, merge.outersortkeys.clone(), merge.outer_presorted_keys, -1.0)?;
                let keys = self.sort_specs(st, &merge.outersortkeys, join.outer.relids)?;
                let (src, added) = self.ensure_sort_keys_in_input(st, outer, &keys);
                added_resjunk |= added;
                sorted(st, src, keys, merge.outer_presorted_keys, estimate(&sort))
            } else {
                let (node, added) = self.make_sort_from_pathkeys_opt(st, outer, &join.outer, &merge.outersortkeys, -1.0, true)?;
                added_resjunk |= added;
                node
            };
        }
        if !merge.innersortkeys.is_empty() {
            let (node, added) = self.make_sort_from_pathkeys_opt(st, inner, &join.inner, &merge.innersortkeys, -1.0, true)?;
            added_resjunk |= added;
            inner = node;
        }
        if merge.materialize_inner {
            let est = Estimate { total_cost: inner.est.total_cost + crate::cost::cpu_operator_cost() * inner.est.rows, ..inner.est };
            let ordering = inner.ordering.clone();
            inner = over(st, inner, est, |input| NodeKind::Materialize(Box::new(MaterializeNode { input })));
            inner.ordering = ordering;
        }
        let outerpathkeys = if merge.outersortkeys.is_empty() { &join.outer.pathkeys } else { &merge.outersortkeys };
        let (mut left_keys, mut right_keys) = (Vec::new(), Vec::new());
        for ((left, right), c) in outer_keys.into_iter().zip(inner_keys).zip(&merge.mergeclauses) {
            let (oeclass, _) = self.mergeclause_classes(*c, join.outer.relids, join.inner.relids);
            let key = outerpathkeys.iter().find(|k| self.p.classes.known(k.class) == oeclass);
            let (descending, nulls_first) = key.map_or((false, false), |k| (k.descending, k.nulls_first));
            left_keys.push(MergeKey { expr: left, descending, nulls_first });
            right_keys.push(MergeKey { expr: right, descending, nulls_first });
        }
        let join_type = join.jointype.executed();
        let layout = crate::join::join_layout(&outer, &inner, join_type);
        let qual = crate::qual_order::filter(st, own);
        let outer_len = outer.vars.len();
        let padding = self.padding(join, best_path.relids, &outer, &inner).map(|(mut vars, mut out)| {
            let keep = match join.jointype {
                JoinType::Anti => orig_inner_len,
                JoinType::RightAnti => orig_outer_len,
                _ => vars.len(),
            };
            vars.truncate(keep);
            out.truncate(keep);
            (vars, out)
        });
        let kind = MergeJoinNode { join_type, inner_unique: join.inner_unique, left: outer, right: inner, left_keys, right_keys, qual };
        let mut node = st.new_node(NodeKind::MergeJoin(Box::new(kind)), layout.1);
        (node.vars, node.est) = (layout.0, estimate(best_path));
        // Strip resjunk sort keys before `above` filters run so outer-join post-filters still re-evaluate
        // expressions (e.g. `COALESCE(b.q1, 1) > 0`) on null-extended rows instead of reusing pre-join values.
        if added_resjunk {
            let kept: Vec<usize> = match join_type {
                crate::plan::JoinType::Semi | crate::plan::JoinType::Anti => (0..orig_outer_len).collect(),
                crate::plan::JoinType::RightSemi | crate::plan::JoinType::RightAnti => (0..orig_inner_len).collect(),
                crate::plan::JoinType::Inner | crate::plan::JoinType::Left | crate::plan::JoinType::Right | crate::plan::JoinType::Full => {
                    (0..orig_outer_len).chain(outer_len..outer_len + orig_inner_len).collect()
                }
            };
            if kept.len() != node.vars.len() {
                let exprs: Vec<BoundExpr> = kept.iter().map(|&i| BoundExpr::input_ref(i as u32, node.out[i].ty)).collect();
                let proj_vars: Vec<BoundExpr> = kept.iter().map(|&i| node.vars[i].clone()).collect();
                let proj_out: Vec<OutCol> = kept.iter().map(|&i| node.out[i].clone()).collect();
                let est = node.est;
                node = st.new_node(NodeKind::Project(Box::new(ProjectNode::new(node, exprs))), proj_out);
                (node.vars, node.est) = (proj_vars, est);
            }
        }
        Ok(self.finish_node(st, node, padding, above))
    }
}

/// A partitioned table without partitions has no scan, but is still read.
fn entry_is_partitioned(st: &PlannerState, r: &crate::plan::UnscannedRelation) -> bool {
    st.ctx.env.snapshot().is_partitioned(r.table.oid)
}

/// A node over `input` that gives its rows as they are.
fn over(st: &PlannerState, input: PlanNode, est: Estimate, kind: impl FnOnce(PlanNode) -> NodeKind) -> PlanNode {
    let (out, vars) = (input.out.clone(), input.vars.clone());
    let mut node = st.new_node(kind(input), out);
    (node.vars, node.est) = (vars, est);
    node
}

/// `input`, sorted by `presorted` of the `keys` already, with a sort on top.
fn sorted(st: &PlannerState, input: PlanNode, keys: Vec<SortKeySpec>, presorted: usize, est: Estimate) -> PlanNode {
    let mut node = over(st, input, est, |input| NodeKind::Sort(Box::new(SortNode { input, keys: keys.clone(), limit: None, presorted })));
    node.ordering = keys;
    node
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

fn name_of(input: &PlanNode, e: &BoundExpr) -> OutCol {
    let known = input.vars.iter().position(|v| v == e).and_then(|i| input.out.get(i));
    known.cloned().unwrap_or_else(|| OutCol { name: "?column?".to_string(), ty: e.ty })
}

/// PG `create_limit_plan` (src/backend/optimizer/plan/createplan.c).
pub(crate) fn create_limit_plan(
    st: &mut PlannerState,
    input: PlanNode,
    count: Option<BoundExpr>,
    offset: Option<BoundExpr>,
    with_ties: bool,
    ties_keys: Vec<SortKeySpec>,
    est: Estimate,
) -> PlanNode {
    let (out, vars, ordering) = (input.out.clone(), input.vars.clone(), input.ordering.clone());
    let kind = NodeKind::Limit(Box::new(LimitNode { input, count, offset, with_ties, ties_keys }));
    let mut node = st.new_node(kind, out);
    node.vars = vars;
    node.est = est;
    node.ordering = ordering;
    node
}

#[cfg(test)]
mod tests {
    use super::common_key_type;
    use crate::context::{PlanContext, PlannerState};
    use crate::logical::{LogicalNode, LogicalPlan, LogicalScan, ScanSource};
    use crate::optimizer::initsplan::{Entry, Problem, UniqueBy};
    use crate::scan_cost::Cost;
    use crate::index::Pick;
    use crate::optimizer::pathnodes::{Path, PathNode, PlannerInfo, RelOptInfo, RelOptKind, ScanPath, Scanned, UniqueMethod};
    use crate::optimizer::relids::{NullSets, Relids};
    use crate::plan::{NodeKind, OutCol, PlanNode, SeqScan, TableRef};
    use pgarbor_catalog::testing::{bootstrapped, with_tables};
    use pgarbor_sql::ir::{BoundExpr, ExprKind, OpExpr, OpRef};
    use pgarbor_types::catalog_data::Volatility;
    use pgarbor_types::{oids, Datum, TypeId};
    use std::rc::Rc;

    fn col(rt: u32, attnum: i16) -> BoundExpr {
        BoundExpr::column(0, rt, attnum, TypeId::INT4)
    }

    fn int4_op(name: &str, oid: u32, l: BoundExpr, r: BoundExpr) -> BoundExpr {
        let op = OpRef { op: oid, proc: 0, name: name.to_string(), volatility: Volatility::Immutable, strict: true, collation: 0 };
        BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op, args: vec![l, r] })), TypeId::INT4)
    }

    fn int4_eq(l: BoundExpr, r: BoundExpr) -> BoundExpr {
        let op = OpRef { op: 96, proc: 0, name: "=".to_string(), volatility: Volatility::Immutable, strict: true, collation: 0 };
        BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op, args: vec![l, r] })), TypeId::BOOL)
    }

    #[test]
    fn common_key_type_handles_builtin_widening_and_rejects_record() {
        let (_kv, env) = bootstrapped().expect("bootstrap");
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: crate::context::PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let st = PlannerState::new(&ctx);
        assert_eq!(common_key_type(&st, TypeId::INT4, TypeId::INT8), Some(TypeId::INT8));
        assert_eq!(common_key_type(&st, TypeId::INT8, TypeId::INT8), Some(TypeId::INT8));
        assert_eq!(common_key_type(&st, TypeId::of(oids::RECORD), TypeId::of(oids::RECORD)), None);
        assert_eq!(common_key_type(&st, TypeId::INT8, TypeId::TEXT), None);
    }

    #[test]
    fn create_unique_plan_keeps_group_key_and_projects_compound_ec_member() -> pgarbor_common::Result<()> {
        let (env, oids) = with_tables(&[("p2", &[("a", oids::INT4), ("b", oids::INT4)])])?;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: crate::context::PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        let lp = LogicalPlan {
            node: LogicalNode::Scan(Box::new(LogicalScan {
                rt_index: 1,
                source: ScanSource::OneRow,
                quals: Vec::new(),
                with_rowid: false,
                system: Vec::new(),
                policies: Vec::new(),
                reads: None,
            })),
            vars: Vec::new(),
            out: Vec::new(),
            rels: vec![1],
            level: 0,
        };
        let mut p = Problem {
            level: 0,
            entries: vec![None, Some(Entry {
                plan: lp.clone(),
                quals: Vec::new(),
                joins: Vec::new(),
                nulled_by: Relids::EMPTY,
                reads: Vec::new(),
                reads_directly: Relids::EMPTY,
                reads_all: Relids::EMPTY,
                read_by: Relids::EMPTY,
                rows: 4.0,
                node: None,
                others: Vec::new(),
                partial: Vec::new(),
                inherits: false,
            })],
            nulls: NullSets::new(),
            base: Relids::one(1),
            outer: Relids::EMPTY,
            specials: Vec::new(),
            fixed: Relids::EMPTY,
            clauses: Vec::new(),
            domains: Vec::new(),
            classes: Default::default(),
            ops: Default::default(),
            computed: Vec::new(),
            join_scopes: Vec::new(),
            seen: Default::default(),
            needed: Default::default(),
            needed_order: Vec::new(),
            security: 0,
            last_serial: 0,
            waiting: Default::default(),
            shares: None,
            view: None,
            limits: (8, 8),
        };
        let t1_b = col(1, 2);
        let compound = int4_op(
            "/",
            526,
            int4_op("+", 551, col(2, 1), col(2, 2)),
            BoundExpr::constant(Datum::Int4(2), TypeId::INT4),
        );
        let clause = p.condition(&st, int4_eq(t1_b.clone(), compound.clone()), Relids::EMPTY);
        let leftover = p.equate(&st, clause, 0)?;
        assert!(leftover.is_none());
        let mut info = PlannerInfo::new(p, Rc::new(lp.clone()), &crate::paths::Goal::default());
        let rel = info.add_rel(RelOptInfo::new(RelOptKind::BaseRel, Relids::one(1), 4.0, 4.0));
        let path = Path {
            parent: rel,
            relids: Relids::one(1),
            required_outer: Relids::EMPTY,
            rows: 4.0,
            width: 8.0,
            cost: Cost { startup: 1.0, total: 2.0 },
            rescan: Cost { startup: 1.0, total: 2.0 },
            disabled_nodes: 0,
            pathkeys: Vec::new(),
            parallel_safe: true,
            parallel_aware: false,
            parallel_workers: 0,
            ppi_clauses: Vec::new(),
            node: PathNode::Scan(ScanPath { of: Scanned::Table(Rc::new(lp)), pick: Pick::Seq, names: Rc::new(Vec::new()), loops: None, searches: false }),
        };
        let table = TableRef {
            oid: oids[0],
            schema: "public".to_string(),
            name: "p2".to_string(),
            alias: "t1_5".to_string(),
            ncols: 2,
            col_types: vec![TypeId::INT4, TypeId::INT4],
            check_as: None,
            select_cols: Vec::new(),
            select_acl: None,
        };
        let mut input = PlanNode::new(
            NodeKind::SeqScan(SeqScan { table, filter: None, with_rowid: false, system: Vec::new(), needed: vec![true, true], sample: None, tid: None }),
            vec![OutCol { name: "a".to_string(), ty: TypeId::INT4 }, OutCol { name: "b".to_string(), ty: TypeId::INT4 }],
        );
        input.vars = vec![col(1, 1), t1_b.clone()];
        let by = UniqueBy { exprs: vec![t1_b.clone()], ops: vec![96], sorts: true, hashes: true, same: vec![compound.clone()] };
        let node = info.create_unique_plan(&mut st, input, &by, UniqueMethod::Hash, &path)?;
        let NodeKind::Project(proj) = node.kind else {
            panic!("expected hidden Project over HashAggregate, got {:?}", node.kind);
        };
        assert_eq!(node.vars, vec![t1_b.clone(), compound]);
        assert_eq!(proj.exprs, vec![t1_b.clone(), t1_b.clone()]);
        let NodeKind::Aggregate(agg) = proj.input.kind else {
            panic!("expected HashAggregate under Project");
        };
        assert_eq!(agg.group_keys, vec![t1_b]);
        Ok(())
    }

    #[test]
    fn sort_key_prefers_targetlist_and_computable_ec_member() -> pgarbor_common::Result<()> {
        let (_kv, env) = bootstrapped().expect("bootstrap");
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: crate::context::PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mk_problem = || Problem {
            level: 0,
            entries: vec![None, None, None],
            nulls: NullSets::new(),
            base: Relids::one(1).with(2),
            outer: Relids::EMPTY,
            specials: Vec::new(),
            fixed: Relids::EMPTY,
            clauses: Vec::new(),
            domains: Vec::new(),
            classes: Default::default(),
            ops: Default::default(),
            computed: Vec::new(),
            join_scopes: Vec::new(),
            seen: Default::default(),
            needed: Default::default(),
            needed_order: Vec::new(),
            security: 0,
            last_serial: 0,
            waiting: Default::default(),
            shares: None,
            view: None,
            limits: (8, 8),
        };
        let t1_a = col(1, 1);
        let t1_b = col(1, 2);
        let t2_a = col(2, 1);
        let t2_b = col(2, 2);
        let coalesce = BoundExpr::new(ExprKind::Coalesce(vec![t2_a.clone(), t1_b.clone()]), TypeId::INT4);
        let coalesce_plus_zero = int4_op("+", 551, coalesce.clone(), BoundExpr::constant(Datum::Int4(0), TypeId::INT4));
        let relids = Relids::one(1).with(2);
        let above = Relids::one(3);

        // Case 1: `t1.a` and `t2.b` are only needed within `{1, 2}`, while `COALESCE(t2.a, t1.b)` is passed above `{1, 2}`.
        // `sort_key` must pick `(COALESCE(t2.a, t1.b) + 0)` (computable from targetlist), not `t1.a`.
        let mut st = PlannerState::new(&ctx);
        st.computed.insert(
            (0, 3),
            Rc::new(crate::placeholder::Computed {
                members: vec![1, 2],
                exprs: vec![(1, coalesce.clone())],
            }),
        );
        let lp_pair = LogicalPlan {
            node: LogicalNode::Scan(Box::new(LogicalScan {
                rt_index: 1,
                source: ScanSource::OneRow,
                quals: Vec::new(),
                with_rowid: false,
                system: Vec::new(),
                policies: Vec::new(),
                reads: None,
            })),
            vars: Vec::new(),
            out: Vec::new(),
            rels: vec![1, 2, 3],
            level: 0,
        };
        let mut p = mk_problem();
        let mut visible = Default::default();
        p.meet_computed(&st, &lp_pair, &Default::default(), &mut visible);
        p.note_needed(&BoundExpr::column(0, 3, 1, TypeId::INT4), above);
        p.note_needed(&t1_a, relids);
        p.note_needed(&t2_b, relids);
        let c1 = p.condition(&st, int4_eq(t1_a.clone(), t2_b.clone()), Relids::EMPTY);
        assert!(p.equate(&st, c1, 0)?.is_none());
        let c2 = p.condition(&st, int4_eq(t1_a.clone(), coalesce_plus_zero.clone()), Relids::EMPTY);
        assert!(p.equate(&st, c2, 0)?.is_none());
        let class = p.find_class(&t1_a, oids::INT4, &Rc::new(vec![1976]), 0).expect("equivalence class");
        let pk = super::PathKey { class, family: 1976, descending: false, nulls_first: false };
        let spec = p.sort_key(&st, &pk, relids)?;
        assert_eq!(spec.expr, coalesce_plus_zero);

        // Case 2: once `t1.a` itself is needed above `{1, 2}`, `t1.a` is in the targetlist and wins.
        p.note_needed(&t1_a, above);
        let spec = p.sort_key(&st, &pk, relids)?;
        assert_eq!(spec.expr, t1_a);
        Ok(())
    }
}
