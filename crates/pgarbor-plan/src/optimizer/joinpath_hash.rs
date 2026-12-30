//! Merge, nested-loop, and hash join path generation helpers for `PlannerInfo`.
use std::rc::Rc;

use pgarbor_common::Result;
use pgarbor_sql::ir::ExprKind;
use crate::optimizer::createplan;

use super::{shares_hash_table, user_alias_hashable, JoinRelPair, JoinStep, MemoizeJoinPair, MergeJoinOpts};
use crate::context::PlannerState;
use crate::logical::{LogicalNode, LogicalPlan};
use crate::optimizer::pathkeys::{get_cheapest_parallel_safe_total_inner, get_cheapest_path_for_pathkeys, pathkeys_contained_in};
use crate::optimizer::pathnode::{compare_path_costs, CostSelector};
use crate::optimizer::pathnodes::{JoinPathExtraData, JoinType, Path, PathKey, PlannerInfo, RelId};
use crate::optimizer::relids::Relids;

struct GenMergeOpts<'a> {
    useallclauses: bool,
    merge_pathkeys: &'a [PathKey],
    is_partial: bool,
}

impl PlannerInfo {
    /// PG `sort_inner_and_outer`.
    pub(super) fn sort_inner_and_outer(&mut self, st: &PlannerState, joinrel: RelId, outerrel: RelId, innerrel: RelId, save_jointype: JoinType, extra: &JoinPathExtraData) -> Result<()> {
        if extra.mergeclause_list.is_empty() {
            return Ok(());
        }
        let (outer, inner) = (self.rels[outerrel].relids, self.rels[innerrel].relids);
        let (Some(outer_path), Some(inner_path)) = (self.rels[outerrel].cheapest_total_path.clone(), self.rels[innerrel].cheapest_total_path.clone()) else { return Ok(()) };
        if outer_path.required_outer.meets(inner) || inner_path.required_outer.meets(outer) {
            return Ok(());
        }
        let Some(outer_path) = self.unique_side(st, outerrel, outer_path, save_jointype == JoinType::UniqueOuter, extra)? else { return Ok(()) };
        let Some(inner_path) = self.unique_side(st, innerrel, inner_path, save_jointype == JoinType::UniqueInner, extra)? else { return Ok(()) };
        let jointype = save_jointype.plain();
        let mut partial: Option<(Rc<Path>, Rc<Path>)> = None;
        if self.considers_partial(joinrel, outerrel) && !matches!(save_jointype, JoinType::UniqueOuter | JoinType::Full | JoinType::Right | JoinType::RightAnti) {
            let cheapest_safe_inner = if inner_path.parallel_safe {
                Some(Rc::clone(&inner_path))
            } else if save_jointype != JoinType::UniqueInner {
                get_cheapest_parallel_safe_total_inner(&self.rels[innerrel].pathlist)
            } else {
                None
            };
            partial = self.rels[outerrel].partial_pathlist.first().cloned().zip(cheapest_safe_inner);
        }
        let all_pathkeys = self.select_outer_pathkeys_for_merge(&extra.mergeclause_list, self.rels[joinrel].relids, outer, inner);
        for front in 0..all_pathkeys.len() {
            let mut outerkeys = all_pathkeys.clone();
            let front_pathkey = outerkeys.remove(front);
            outerkeys.insert(0, front_pathkey);
            let cur_mergeclauses = self.find_mergeclauses_for_outer_pathkeys(&outerkeys, &extra.mergeclause_list, outer, inner);
            let innerkeys = self.make_inner_pathkeys_for_merge(&cur_mergeclauses, &outerkeys, outer, inner);
            let merge_pathkeys = self.build_join_pathkeys(joinrel, jointype, &outerkeys);
            let step = JoinStep { joinrel, jointype, extra };
            self.try_mergejoin_path(st, step, (&outer_path, &outerkeys), (&inner_path, &innerkeys), MergeJoinOpts { pathkeys: &merge_pathkeys, mergeclauses: &cur_mergeclauses, is_partial: false })?;
            if let Some((partial_outer, safe_inner)) = &partial {
                self.try_mergejoin_path(st, step, (partial_outer, &outerkeys), (safe_inner, &innerkeys), MergeJoinOpts { pathkeys: &merge_pathkeys, mergeclauses: &cur_mergeclauses, is_partial: true })?;
            }
        }
        Ok(())
    }

    /// PG `generate_mergejoin_paths`.
    fn generate_mergejoin_paths(
        &mut self,
        st: &PlannerState,
        rels: JoinRelPair,
        extra: &JoinPathExtraData,
        outerpath: &Rc<Path>,
        inner_cheapest_total: &Rc<Path>,
        opts: GenMergeOpts<'_>,
    ) -> Result<()> {
        let JoinRelPair { joinrel, innerrel, jointype: save_jointype, .. } = rels;
        let GenMergeOpts { useallclauses, merge_pathkeys, is_partial } = opts;
        let jointype = save_jointype.plain();
        let step = JoinStep { joinrel, jointype, extra };
        let (outer, inner) = (outerpath.relids, self.rels[innerrel].relids);
        let mergeclauses = self.find_mergeclauses_for_outer_pathkeys(&outerpath.pathkeys, &extra.mergeclause_list, outer, inner);
        if mergeclauses.is_empty() && jointype != JoinType::Full {
            return Ok(());
        }
        if useallclauses && mergeclauses.len() != extra.mergeclause_list.len() {
            return Ok(());
        }
        let innersortkeys = self.make_inner_pathkeys_for_merge(&mergeclauses, &outerpath.pathkeys, outer, inner);
        self.try_mergejoin_path(st, step, (outerpath, &[]), (inner_cheapest_total, &innersortkeys), MergeJoinOpts { pathkeys: merge_pathkeys, mergeclauses: &mergeclauses, is_partial })?;
        if save_jointype == JoinType::UniqueInner {
            return Ok(());
        }
        let sorted = pathkeys_contained_in(&innersortkeys, &inner_cheapest_total.pathkeys);
        let mut cheapest_startup_inner = sorted.then(|| Rc::clone(inner_cheapest_total));
        let mut cheapest_total_inner = cheapest_startup_inner.clone();
        let num_sortkeys = innersortkeys.len();
        for sortkeycnt in (1..=num_sortkeys).rev() {
            let trialsortkeys = &innersortkeys[..sortkeycnt];
            let mut newclauses: Option<Vec<usize>> = None;
            let clauses_now = |s: &PlannerInfo| {
                if sortkeycnt < num_sortkeys { s.trim_mergeclauses_for_inner_pathkeys(&mergeclauses, trialsortkeys, outer, inner) } else { mergeclauses.clone() }
            };
            let innerpath = get_cheapest_path_for_pathkeys(&self.rels[innerrel].pathlist, trialsortkeys, Relids::EMPTY, CostSelector::Total, is_partial);
            if let Some(innerpath) = innerpath
                && cheapest_total_inner.as_ref().is_none_or(|c| compare_path_costs(&innerpath, c, CostSelector::Total).is_lt()) {
                    let clauses = clauses_now(self);
                    self.try_mergejoin_path(st, step, (outerpath, &[]), (&innerpath, &[]), MergeJoinOpts { pathkeys: merge_pathkeys, mergeclauses: &clauses, is_partial })?;
                    newclauses = Some(clauses);
                    cheapest_total_inner = Some(innerpath);
                }
            let innerpath = get_cheapest_path_for_pathkeys(&self.rels[innerrel].pathlist, trialsortkeys, Relids::EMPTY, CostSelector::Startup, is_partial);
            if let Some(innerpath) = innerpath
                && cheapest_startup_inner.as_ref().is_none_or(|c| compare_path_costs(&innerpath, c, CostSelector::Startup).is_lt()) {
                    if !cheapest_total_inner.as_ref().is_some_and(|c| Rc::ptr_eq(c, &innerpath)) {
                        let clauses = newclauses.unwrap_or_else(|| clauses_now(self));
                        self.try_mergejoin_path(st, step, (outerpath, &[]), (&innerpath, &[]), MergeJoinOpts { pathkeys: merge_pathkeys, mergeclauses: &clauses, is_partial })?;
                    }
                    cheapest_startup_inner = Some(innerpath);
                }
            if useallclauses {
                break;
            }
        }
        Ok(())
    }

    /// PG `match_unsorted_outer`.
    pub(super) fn match_unsorted_outer(&mut self, st: &PlannerState, joinrel: RelId, outerrel: RelId, innerrel: RelId, save_jointype: JoinType, extra: &JoinPathExtraData) -> Result<()> {
        if save_jointype == JoinType::RightSemi {
            return Ok(());
        }
        let nestjoin_ok = !matches!(save_jointype, JoinType::Right | JoinType::RightAnti | JoinType::Full);
        let useallclauses = !nestjoin_ok;
        let jointype = save_jointype.plain();
        let (outer, inner) = (self.rels[outerrel].relids, self.rels[innerrel].relids);
        let mut inner_cheapest_total = self.rels[innerrel].cheapest_total_path.clone().filter(|p| !p.required_outer.meets(outer));
        let mut matpath: Option<Rc<Path>> = None;
        if save_jointype == JoinType::UniqueInner {
            let Some(path) = inner_cheapest_total.take() else { return Ok(()) };
            inner_cheapest_total = self.unique_side(st, innerrel, path, true, extra)?;
            if inner_cheapest_total.is_none() {
                return Ok(());
            }
        } else if nestjoin_ok && st.ctx.options.enable_material {
            matpath = inner_cheapest_total.as_ref().filter(|p| !p.materializes_output()).map(|p| Rc::new(self.create_material_path(st, p)));
        }
        for mut outerpath in self.rels[outerrel].pathlist.clone() {
            if outerpath.required_outer.meets(inner) {
                continue;
            }
            if save_jointype == JoinType::UniqueOuter {
                if !self.rels[outerrel].cheapest_total_path.as_ref().is_some_and(|c| Rc::ptr_eq(c, &outerpath)) {
                    continue;
                }
                let Some(unique) = self.unique_side(st, outerrel, outerpath, true, extra)? else { continue };
                outerpath = unique;
            }
            let merge_pathkeys = self.build_join_pathkeys(joinrel, jointype, &outerpath.pathkeys);
            let step = JoinStep { joinrel, jointype, extra };
            let rels = JoinRelPair { joinrel, outerrel, innerrel, jointype };
            if save_jointype == JoinType::UniqueInner {
                if let Some(innerpath) = &inner_cheapest_total {
                    self.try_nestloop_path(st, step, &outerpath, innerpath, &merge_pathkeys)?;
                }
            } else if nestjoin_ok {
                for innerpath in self.rels[innerrel].cheapest_parameterized_paths.clone() {
                    self.try_nestloop_path(st, step, &outerpath, &innerpath, &merge_pathkeys)?;
                    let memo_rels = MemoizeJoinPair { outerrel, innerrel, jointype };
                    if let Some(mpath) = self.get_memoize_path(st, memo_rels, &innerpath, &outerpath, extra)? {
                        self.try_nestloop_path(st, step, &outerpath, &mpath, &merge_pathkeys)?;
                    }
                }
                if let Some(matpath) = &matpath {
                    self.try_nestloop_path(st, step, &outerpath, matpath, &merge_pathkeys)?;
                }
            }
            if save_jointype == JoinType::UniqueOuter {
                continue;
            }
            if let Some(innerpath) = &inner_cheapest_total {
                let save_rels = JoinRelPair { jointype: save_jointype, ..rels };
                self.generate_mergejoin_paths(st, save_rels, extra, &outerpath, innerpath, GenMergeOpts { useallclauses, merge_pathkeys: &merge_pathkeys, is_partial: false })?;
            }
        }
        if self.considers_partial(joinrel, outerrel) && !matches!(save_jointype, JoinType::UniqueOuter | JoinType::Full | JoinType::Right | JoinType::RightAnti) {
            if nestjoin_ok {
                self.consider_parallel_nestloop(st, joinrel, outerrel, innerrel, save_jointype, extra)?;
            }
            if !inner_cheapest_total.as_ref().is_some_and(|p| p.parallel_safe) {
                if save_jointype == JoinType::UniqueInner {
                    return Ok(());
                }
                inner_cheapest_total = get_cheapest_parallel_safe_total_inner(&self.rels[innerrel].pathlist);
            }
            if let Some(innerpath) = inner_cheapest_total {
                let rels = JoinRelPair { joinrel, outerrel, innerrel, jointype: save_jointype };
                self.consider_parallel_mergejoin(st, rels, extra, &innerpath)?;
            }
        }
        Ok(())
    }

    /// PG `consider_parallel_mergejoin`.
    fn consider_parallel_mergejoin(&mut self, st: &PlannerState, rels: JoinRelPair, extra: &JoinPathExtraData, inner_cheapest_total: &Rc<Path>) -> Result<()> {
        for outerpath in self.rels[rels.outerrel].partial_pathlist.clone() {
            let merge_pathkeys = self.build_join_pathkeys(rels.joinrel, rels.jointype, &outerpath.pathkeys);
            self.generate_mergejoin_paths(st, rels, extra, &outerpath, inner_cheapest_total, GenMergeOpts { useallclauses: false, merge_pathkeys: &merge_pathkeys, is_partial: true })?;
        }
        Ok(())
    }

    /// PG `consider_parallel_nestloop`.
    fn consider_parallel_nestloop(&mut self, st: &PlannerState, joinrel: RelId, outerrel: RelId, innerrel: RelId, save_jointype: JoinType, extra: &JoinPathExtraData) -> Result<()> {
        let jointype = save_jointype.plain();
        let outer = self.rels[outerrel].relids;
        let Some(inner_cheapest_total) = self.rels[innerrel].cheapest_total_path.clone() else { return Ok(()) };
        let keeps = save_jointype != JoinType::UniqueInner
            && st.ctx.options.enable_material
            && inner_cheapest_total.parallel_safe
            && !inner_cheapest_total.required_outer.meets(outer)
            && !inner_cheapest_total.materializes_output();
        let matpath = keeps.then(|| Rc::new(self.create_material_path(st, &inner_cheapest_total)));
        for outerpath in self.rels[outerrel].partial_pathlist.clone() {
            let pathkeys = self.build_join_pathkeys(joinrel, jointype, &outerpath.pathkeys);
            for mut innerpath in self.rels[innerrel].cheapest_parameterized_paths.clone() {
                if !innerpath.parallel_safe {
                    continue;
                }
                if save_jointype == JoinType::UniqueInner {
                    if !Rc::ptr_eq(&innerpath, &inner_cheapest_total) {
                        continue;
                    }
                    let Some(unique) = self.unique_side(st, innerrel, innerpath, true, extra)? else { continue };
                    innerpath = unique;
                }
                let step = JoinStep { joinrel, jointype, extra };
                let memo_rels = MemoizeJoinPair { outerrel, innerrel, jointype };
                self.try_partial_nestloop_path(st, step, &outerpath, &innerpath, &pathkeys)?;
                if let Some(mpath) = self.get_memoize_path(st, memo_rels, &innerpath, &outerpath, extra)? {
                    self.try_partial_nestloop_path(st, step, &outerpath, &mpath, &pathkeys)?;
                }
            }
            if let Some(matpath) = &matpath {
                self.try_partial_nestloop_path(st, JoinStep { joinrel, jointype, extra }, &outerpath, matpath, &pathkeys)?;
            }
        }
        Ok(())
    }

    /// PG `hash_inner_and_outer`.
    pub(super) fn hash_inner_and_outer(&mut self, st: &PlannerState, joinrel: RelId, outerrel: RelId, innerrel: RelId, save_jointype: JoinType, extra: &JoinPathExtraData) -> Result<()> {
        let relids = self.rels[joinrel].relids;
        let (outer, inner) = (self.rels[outerrel].relids, self.rels[innerrel].relids);
        let usable = |p: &mut PlannerInfo, c: &usize| {
            let c = &p.p.clauses[*c];
            if (save_jointype.is_outer_join() && c.filters_in(relids))
                || !c.hashes
                || !(createplan::can_compare(st, c) || user_alias_hashable(st, c))
            {
                return false;
            }
            let Some(outer_is_left) = c.sides(outer, inner) else { return false };
            // PG joinpath.c:2371-2373: a clause whose outer side is on the right needs a commutator.
            if !outer_is_left {
                let op = match &c.expr.kind {
                    ExprKind::Op(o) => o.op.op,
                    _ => return false,
                };
                if !p.p.ops.facts(st, op).is_some_and(|f| f.commutator != 0) {
                    return false;
                }
            }
            true
        };
        let hashclauses: Vec<usize> = extra.restrictlist.iter().copied().filter(|c| usable(self, c)).collect();
        if hashclauses.is_empty() {
            return Ok(());
        }
        let cheapest_startup_outer = self.rels[outerrel].cheapest_startup_path.clone();
        let (Some(cheapest_total_outer), Some(mut cheapest_total_inner)) = (self.rels[outerrel].cheapest_total_path.clone(), self.rels[innerrel].cheapest_total_path.clone()) else {
            return Ok(());
        };
        if cheapest_total_outer.required_outer.meets(inner) || cheapest_total_inner.required_outer.meets(outer) {
            return Ok(());
        }
        let jointype = save_jointype.plain();
        let step = JoinStep { joinrel, jointype, extra };
        match save_jointype {
            JoinType::UniqueOuter => {
                let Some(unique) = self.unique_side(st, outerrel, cheapest_total_outer, true, extra)? else { return Ok(()) };
                self.try_hashjoin_path(st, step, &unique, &cheapest_total_inner, &hashclauses)?;
            }
            JoinType::UniqueInner => {
                let Some(unique) = self.unique_side(st, innerrel, cheapest_total_inner, true, extra)? else { return Ok(()) };
                cheapest_total_inner = unique;
                self.try_hashjoin_path(st, step, &cheapest_total_outer, &cheapest_total_inner, &hashclauses)?;
                if let Some(startup) = cheapest_startup_outer.filter(|s| !Rc::ptr_eq(s, &cheapest_total_outer)) {
                    self.try_hashjoin_path(st, step, &startup, &cheapest_total_inner, &hashclauses)?;
                }
            }
            _ => {
                if let Some(startup) = &cheapest_startup_outer {
                    self.try_hashjoin_path(st, step, startup, &cheapest_total_inner, &hashclauses)?;
                }
                for outerpath in self.rels[outerrel].cheapest_parameterized_paths.clone() {
                    if outerpath.required_outer.meets(inner) {
                        continue;
                    }
                    for innerpath in self.rels[innerrel].cheapest_parameterized_paths.clone() {
                        let done = cheapest_startup_outer.as_ref().is_some_and(|s| Rc::ptr_eq(s, &outerpath)) && Rc::ptr_eq(&innerpath, &cheapest_total_inner);
                        if !innerpath.required_outer.meets(outer) && !done {
                            self.try_hashjoin_path(st, step, &outerpath, &innerpath, &hashclauses)?;
                        }
                    }
                }
            }
        }
        if !self.considers_partial(joinrel, outerrel) || matches!(save_jointype, JoinType::UniqueOuter | JoinType::RightSemi) {
            return Ok(());
        }
        let Some(cheapest_partial_outer) = self.rels[outerrel].partial_pathlist.first().cloned() else { return Ok(()) };
        let cheapest_partial_inner = self.rels[innerrel].partial_pathlist.first().cloned();
        if save_jointype != JoinType::UniqueInner && st.ctx.options.parallel.hash && shares_hash_table(jointype)
            && let Some(partial_inner) = cheapest_partial_inner {
                self.try_partial_hashjoin_path(st, step, &cheapest_partial_outer, &partial_inner, &hashclauses, true)?;
            }
        let cheapest_safe_inner = if matches!(save_jointype, JoinType::Full | JoinType::Right | JoinType::RightAnti) {
            None
        } else if cheapest_total_inner.parallel_safe {
            Some(cheapest_total_inner)
        } else if save_jointype != JoinType::UniqueInner {
            get_cheapest_parallel_safe_total_inner(&self.rels[innerrel].pathlist)
        } else {
            None
        };
        if let Some(safe_inner) = cheapest_safe_inner {
            self.try_partial_hashjoin_path(st, step, &cheapest_partial_outer, &safe_inner, &hashclauses, false)?;
        }
        Ok(())
    }

    /// PG `select_mergejoin_clauses`: the conditions a merge join can go by, and whether there can be one.
    pub(super) fn select_mergejoin_clauses(&mut self, st: &PlannerState, joinrel: Relids, (outer, inner): (Relids, Relids), restrictlist: &[usize], jointype: JoinType) -> (Vec<usize>, bool) {
        let mut result_list = Vec::new();
        // An equality of two types is no key here, and still lets a RIGHT or FULL join run (`join::two_types`).
        let (mut have_nonmergeable_joinclause, mut hashed) = (false, false);
        for id in restrictlist {
            let c = &self.p.clauses[*id];
            if jointype.is_outer_join() && c.filters_in(joinrel) {
                continue;
            }
            if !c.joins || c.families.is_empty() || !createplan::can_compare(st, c) {
                match c.sides(outer, inner) {
                    Some(outer_is_left) => {
                        if let Some(op) = crate::join::equality_of_two_types(&c.expr) {
                            (have_nonmergeable_joinclause, hashed) = (have_nonmergeable_joinclause || !op.can_merge, hashed || op.can_hash);
                        } else if c.joins && !c.expr.is_volatile_around_sublinks() && let ExprKind::Op(o) = &c.expr.kind {
                            let info = st.ctx.env.operator_info(o.op.op);
                            let commutable = info.as_ref().is_some_and(|i| i.name == "=" && (outer_is_left || i.commutator != 0));
                            have_nonmergeable_joinclause |= !(commutable && info.as_ref().is_some_and(|i| i.can_merge));
                            hashed |= commutable && info.as_ref().is_some_and(|i| i.can_hash);
                        } else {
                            have_nonmergeable_joinclause |= !matches!(c.expr.kind, ExprKind::Const(_));
                        }
                    }
                    None => have_nonmergeable_joinclause |= !matches!(c.expr.kind, ExprKind::Const(_)),
                }
                continue;
            }
            // `EC_MUST_BE_REDUNDANT`.
            let must_be_redundant = |class: Option<usize>| class.is_none_or(|id| self.p.classes.get(id).has_const);
            let Some(outer_is_left) = c.sides(outer, inner) else {
                have_nonmergeable_joinclause = true;
                continue;
            };
            // PG joinpath.c:2671-2676: if clause has form "inner op outer", require valid commutator.
            if !outer_is_left {
                let commutable = matches!(&c.expr.kind, ExprKind::Op(o) if self.p.ops.facts(st, o.op.op).is_some_and(|f| f.commutator != 0));
                if !commutable {
                    have_nonmergeable_joinclause = true;
                    continue;
                }
            }
            if must_be_redundant(c.left_class) || must_be_redundant(c.right_class) {
                have_nonmergeable_joinclause = true;
                continue;
            }
            result_list.push(*id);
        }
        // A clause that only hashes leaves no hash keys here: a merge join without them stands in for PG's hash join.
        let stands_in = hashed && !result_list.iter().any(|c| self.p.clauses[*c].hashes);
        let mergejoin_allowed = match jointype {
            JoinType::RightSemi => false,
            JoinType::Right | JoinType::RightAnti | JoinType::Full => !have_nonmergeable_joinclause || stands_in,
            _ => true,
        };
        (result_list, mergejoin_allowed)
    }

    /// PG `innerrel_is_unique`: the conditions leave at most one row of `innerrel` for each outer row.
    pub(super) fn innerrel_is_unique(&mut self, st: &PlannerState, joinrelids: Relids, outerrelids: Relids, innerrel: RelId, outer_join: bool, restrictlist: &[usize]) -> Result<bool> {
        if restrictlist.is_empty() && self.rels[innerrel].is_join() {
            return Ok(false);
        }
        let innerrelids = self.rels[innerrel].relids;
        let Some(entry) = innerrelids.single().and_then(|id| self.p.entry(id)) else { return Ok(false) };
        let member = self.rels[innerrel].child.clone();
        let known = (member.is_some().then_some(innerrel), innerrelids, outerrelids);
        if let Some(known) = self.unique_for_rels.get(&known) {
            return Ok(*known);
        }
        let mut keys = Vec::new();
        for c in restrictlist.iter().map(|c| &self.p.clauses[*c]) {
            if (outer_join && c.filters_in(joinrelids)) || !c.joins || c.families.is_empty() {
                continue;
            }
            let (Some(outer_is_left), Some((a, b))) = (c.sides(outerrelids, innerrelids), c.operands()) else { continue };
            keys.push((self.p.plain(&c.compared(if outer_is_left { b } else { a }))?, c.families.to_vec()));
        }
        let unique = match &member {
            _ if keys.is_empty() => false,
            // A member goes by its own indexes.
            Some(child) => match innerrelids.single().and_then(|id| child.members.get(&id)) {
                Some((scan, _)) => {
                    for (key, _) in &mut keys {
                        *key = child.adjust(key.clone())?;
                    }
                    let plan = LogicalPlan { node: LogicalNode::Scan(Box::new(scan.as_ref().clone())), ..entry.plan.clone() };
                    crate::join::is_unique_by(st, &plan, &keys)
                }
                None => false,
            },
            None => crate::join::is_unique_by(st, &entry.plan, &keys),
        };
        self.unique_for_rels.insert(known, unique);
        Ok(unique)
    }
}
