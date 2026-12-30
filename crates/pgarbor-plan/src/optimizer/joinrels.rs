//! Ported from PostgreSQL's `src/backend/optimizer/path/joinrels.c` under the PostgreSQL License (THIRD_PARTY_NOTICES.md).
//!
//! Which rels can be joined with each other, all sets of two members first, then all sets of three from these, and so on.
use std::rc::Rc;

use pgarbor_common::{PgError, Result};
use pgarbor_sql::ir::ExprKind;
use pgarbor_types::Datum;

use super::initsplan::{Kind, Problem, Special};
use super::pathnode::set_cheapest;
use super::pathnodes::{JoinType, PlannerInfo, RelId};
use super::relids::Relids;
use crate::context::PlannerState;

/// The children of two rels that are joined with each other, by the partitions of the join.
type PartPairs = Vec<(Option<RelId>, Option<RelId>)>;

impl PlannerInfo {
    /// PG `join_search_one_level`.
    pub(crate) fn join_search_one_level(&mut self, st: &mut PlannerState, level: usize) -> Result<()> {
        let initial = self.join_rel_level[1].clone();
        let from = |same: bool, i: usize| if same { i + 1 } else { 0 };
        for (i, old_rel) in self.join_rel_level[level - 1].clone().into_iter().enumerate() {
            let r = &self.rels[old_rel];
            if !r.joininfo.is_empty() || r.has_eclass_joins || self.has_join_restriction(old_rel) {
                // `make_rels_by_clause_joins`.
                for other_rel in &initial[from(level == 2, i)..] {
                    let apart = !self.rels[old_rel].relids.meets(self.rels[*other_rel].relids);
                    if apart && (self.have_relevant_joinclause(old_rel, *other_rel) || self.have_join_order_restriction(st, old_rel, *other_rel)?) {
                        self.make_join_rel(st, old_rel, *other_rel, level)?;
                    }
                }
            } else {
                self.make_rels_by_clauseless_joins(st, old_rel, &initial, level)?;
            }
        }
        // Bushy plans: a rel of `k` members with one of the others.
        for k in 2..=level / 2 {
            let other_level = level - k;
            for (i, old_rel) in self.join_rel_level[k].clone().into_iter().enumerate() {
                let r = &self.rels[old_rel];
                if r.joininfo.is_empty() && !r.has_eclass_joins && !self.has_join_restriction(old_rel) {
                    continue;
                }
                for new_rel in self.join_rel_level[other_level].clone().into_iter().skip(from(k == other_level, i)) {
                    let apart = !self.rels[old_rel].relids.meets(self.rels[new_rel].relids);
                    if apart && (self.have_relevant_joinclause(old_rel, new_rel) || self.have_join_order_restriction(st, old_rel, new_rel)?) {
                        self.make_join_rel(st, old_rel, new_rel, level)?;
                    }
                }
            }
        }
        if self.join_rel_level[level].is_empty() {
            for old_rel in self.join_rel_level[level - 1].clone() {
                self.make_rels_by_clauseless_joins(st, old_rel, &initial, level)?;
            }
        }
        Ok(())
    }

    /// PG `make_rels_by_clauseless_joins`.
    fn make_rels_by_clauseless_joins(&mut self, st: &mut PlannerState, old_rel: RelId, other_rels: &[RelId], level: usize) -> Result<()> {
        for other_rel in other_rels {
            if !self.rels[*other_rel].relids.meets(self.rels[old_rel].relids) {
                self.make_join_rel(st, old_rel, *other_rel, level)?;
            }
        }
        Ok(())
    }

    /// PG `join_is_legal`: whether the two rels can be joined next; then the outer join or semijoin that this is, and
    /// whether `rel2` is its left side.
    fn join_is_legal(&mut self, st: &PlannerState, rel1: RelId, rel2: RelId) -> Result<Option<Option<(usize, bool)>>> {
        let (relids1, relids2) = (self.rels[rel1].relids, self.rels[rel2].relids);
        let joinrelids = relids1.or(relids2);
        let mut match_sjinfo: Option<(usize, bool, bool)> = None;
        let mut must_be_leftjoin = false;
        for i in 0..self.p.specials.len() {
            let s = &self.p.specials[i];
            let (left, right) = (s.min_left, s.min_right);
            if !right.meets(joinrelids) || joinrelids.within(right) || (left.within(relids1) && right.within(relids1)) || (left.within(relids2) && right.within(relids2)) {
                continue;
            }
            let semi = s.kind == Kind::Semi;
            if semi && ((s.right.within(relids1) && s.right != relids1) || (s.right.within(relids2) && s.right != relids2)) {
                continue;
            }
            let (kind, syn_right, read_left) = (s.kind, s.right, s.read_left);
            let matched = if left.within(relids1) && right.within(relids2) {
                Some((i, false, false))
            } else if left.within(relids2) && right.within(relids1) {
                Some((i, true, false))
            } else if semi && syn_right == relids2 && self.create_unique_path(st, rel2, i)?.is_some() {
                Some((i, false, true))
            } else if semi && syn_right == relids1 && self.create_unique_path(st, rel1, i)?.is_some() {
                Some((i, true, true))
            } else {
                None
            };
            if let Some((_, reversed, _)) = matched {
                // The condition reads its left side, which may not have done a semijoin that leaves out what it reads.
                if read_left.meets(self.p.not_passed_on(if reversed { relids2 } else { relids1 })) || match_sjinfo.is_some() {
                    return Ok(None);
                }
                match_sjinfo = matched;
            } else {
                if relids1.meets(right) && relids2.meets(right) {
                    continue;
                }
                if kind != Kind::Left || joinrelids.meets(left) {
                    return Ok(None);
                }
                must_be_leftjoin = true;
            }
        }
        let special = match_sjinfo.map(|m| &self.p.specials[m.0]);
        if must_be_leftjoin && !special.is_some_and(|s| s.kind == Kind::Left && s.strict) {
            return Ok(None);
        }
        let (r1, r2) = (&self.rels[rel1], &self.rels[rel2]);
        let (lateral_fwd, lateral_rev) = (relids1.meets(r2.lateral_relids), relids2.meets(r1.lateral_relids));
        if lateral_fwd && lateral_rev {
            return Ok(None);
        }
        let full = special.is_some_and(|s| s.kind == Kind::Full);
        if lateral_fwd && (match_sjinfo.is_some_and(|m| m.1 || m.2) || full || !relids1.meets(r2.direct_lateral_relids)) {
            return Ok(None);
        }
        if lateral_rev && (match_sjinfo.is_some_and(|m| !m.1 || m.2) || full || !relids2.meets(r1.direct_lateral_relids)) {
            return Ok(None);
        }
        let join_lateral_rels = r1.lateral_relids.or(r2.lateral_relids).minus(joinrelids);
        if !join_lateral_rels.is_empty() {
            let mut join_plus_rhs = joinrelids;
            loop {
                let more = self.p.specials.iter().filter(|s| s.kind != Kind::Full && s.min_left.meets(join_plus_rhs)).fold(join_plus_rhs, |all, s| all.or(s.min_right));
                // What reads one of these from outside cannot give the join a value, and is joined as a whole.
                let more = self.initial_rels.iter().map(|r| &self.rels[*r]).filter(|r| r.lateral_relids.meets(more)).fold(more, |all, r| all.or(r.relids));
                if more == join_plus_rhs {
                    break;
                }
                join_plus_rhs = more;
            }
            if join_plus_rhs.meets(join_lateral_rels) {
                return Ok(None);
            }
            // PG `join_is_legal`: if minimum parameterization includes an outer-join relid,
            // neither input of that outer join can lie within `join_plus_rhs`.
            for s in &self.p.specials {
                if s.id != 0 && join_lateral_rels.has(s.id) && (join_plus_rhs.meets(s.min_left) || join_plus_rhs.meets(s.min_right)) {
                    return Ok(None);
                }
            }
        }
        Ok(Some(match_sjinfo.map(|m| (m.0, m.1))))
    }

    /// PG `make_join_rel`. A rel that was not known is added to `join_rel_level[level]`.
    pub(crate) fn make_join_rel(&mut self, st: &mut PlannerState, rel1: RelId, rel2: RelId, level: usize) -> Result<Option<RelId>> {
        let Some(matched) = self.join_is_legal(st, rel1, rel2)? else { return Ok(None) };
        let joinrelids = self.rels[rel1].relids.or(self.rels[rel2].relids);
        let special = matched.map(|m| m.0);
        let sjinfo = special.map(|i| self.p.specials[i].clone());
        let (rel1, rel2) = if matched.is_some_and(|m| m.1) { (rel2, rel1) } else { (rel1, rel2) };
        let joinrelids = self.add_outer_joins_to_relids(joinrelids, sjinfo.as_ref());
        let sjinfo = sjinfo.unwrap_or_else(|| init_dummy_sjinfo(self.rels[rel1].relids, self.rels[rel2].relids));
        let restrictlist = self.build_joinrel_restrictlist(st, joinrelids, rel1, rel2, &sjinfo);
        let joinrel = match self.find_join_rel(joinrelids) {
            Some(joinrel) => joinrel,
            None => {
                let joinrel = self.build_join_rel(st, joinrelids, rel1, rel2, &sjinfo, &restrictlist)?;
                if let Some(level) = self.join_rel_level.get_mut(level) {
                    level.push(joinrel);
                }
                joinrel
            }
        };
        if !self.rels[joinrel].is_dummy() {
            self.populate_joinrel_with_paths(st, rel1, rel2, joinrel, (&sjinfo, special), &restrictlist)?;
        }
        Ok(Some(joinrel))
    }

    /// PG `add_outer_joins_to_relids`: the outer joins that are done when `input_relids` are joined by `sjinfo`.
    fn add_outer_joins_to_relids(&self, input_relids: Relids, sjinfo: Option<&Special>) -> Relids {
        let Some(s) = sjinfo.filter(|s| s.id != 0) else { return input_relids };
        if s.kind != Kind::Left {
            return input_relids.with(s.id);
        }
        if !s.below_left.within(input_relids) {
            return input_relids;
        }
        let mut out = input_relids.with(s.id);
        let mut commute_above_rels = s.above_left;
        if !commute_above_rels.is_empty() {
            for o in self.p.specials.iter().filter(|o| o.id != s.id && o.id != 0 && o.kind == Kind::Left) {
                let ready = o.min_left.within(out) && o.min_right.within(out) && o.below_left.within(out);
                if commute_above_rels.has(o.id) && !out.has(o.id) && ready {
                    out = out.with(o.id);
                    commute_above_rels = commute_above_rels.or(o.above_left);
                }
            }
        }
        out
    }

    /// PG `mark_dummy_rel`.
    pub(crate) fn mark_dummy_rel(&mut self, rel: RelId) {
        if self.rels[rel].is_dummy() {
            return;
        }
        let path = self.create_dummy_path(rel, self.rels[rel].lateral_relids);
        let r = &mut self.rels[rel];
        r.rows = 0.0;
        r.partial_pathlist.clear();
        r.pathlist = vec![Rc::new(path)];
        set_cheapest(r);
    }

    /// PG `populate_joinrel_with_paths`.
    fn populate_joinrel_with_paths(&mut self, st: &mut PlannerState, rel1: RelId, rel2: RelId, joinrel: RelId, sjinfo: (&Special, Option<usize>), restrictlist: &[usize]) -> Result<()> {
        let relids = self.rels[joinrel].relids;
        // `restriction_is_constant_false`.
        let constant_false = |p: &Problem, only_pushed_down: bool| {
            restrictlist.iter().map(|c| &p.clauses[*c]).any(|c| {
                (!only_pushed_down || c.filters_in(relids)) && matches!(&c.expr.kind, ExprKind::Const(v) if !matches!(v, Datum::Bool(true)))
            })
        };
        let (dummy1, dummy2) = (self.rels[rel1].is_dummy(), self.rels[rel2].is_dummy());
        let nothing = match sjinfo.0.kind {
            Kind::Inner | Kind::Semi => dummy1 || dummy2 || constant_false(&self.p, false),
            Kind::Left | Kind::Anti => dummy1 || constant_false(&self.p, true),
            Kind::Full => (dummy1 && dummy2) || constant_false(&self.p, true),
        };
        let both = |s: &mut PlannerInfo, forward: JoinType, backward: JoinType| -> Result<()> {
            s.add_paths_to_joinrel(st, super::joinpath::JoinRelPair { joinrel, outerrel: rel1, innerrel: rel2, jointype: forward }, sjinfo, restrictlist)?;
            s.add_paths_to_joinrel(st, super::joinpath::JoinRelPair { joinrel, outerrel: rel2, innerrel: rel1, jointype: backward }, sjinfo, restrictlist)
        };
        if sjinfo.0.kind == Kind::Semi {
            let mut done = false;
            if sjinfo.0.min_left.within(self.rels[rel1].relids) && sjinfo.0.min_right.within(self.rels[rel2].relids) {
                if nothing {
                    self.mark_dummy_rel(joinrel);
                    done = true;
                } else {
                    both(self, JoinType::Semi, JoinType::RightSemi)?;
                }
            }
            if !done && sjinfo.0.right == self.rels[rel2].relids
                && let Some(special) = sjinfo.1
                    && self.create_unique_path(st, rel2, special)?.is_some() {
                        if nothing {
                            self.mark_dummy_rel(joinrel);
                        } else {
                            both(self, JoinType::UniqueInner, JoinType::UniqueOuter)?;
                        }
                    }
        } else if nothing {
            self.mark_dummy_rel(joinrel);
        } else {
            let left_like = matches!(sjinfo.0.kind, Kind::Left | Kind::Anti);
            if left_like && !dummy2 && constant_false(&self.p, false) && self.rels[rel2].relids.within(sjinfo.0.right) {
                self.mark_dummy_rel(rel2);
            }
            match sjinfo.0.kind {
                Kind::Inner | Kind::Semi => both(self, JoinType::Inner, JoinType::Inner)?,
                Kind::Left => both(self, JoinType::Left, JoinType::Right)?,
                Kind::Anti => both(self, JoinType::Anti, JoinType::RightAnti)?,
                Kind::Full => {
                    both(self, JoinType::Full, JoinType::Full)?;
                    if self.rels[joinrel].pathlist.is_empty() {
                        return Err(crate::join::full_join_error());
                    }
                }
            }
        }
        self.try_partitionwise_join(st, rel1, rel2, joinrel, sjinfo, restrictlist)
    }

    /// PG `have_relevant_joinclause`.
    fn have_relevant_joinclause(&self, rel1: RelId, rel2: RelId) -> bool {
        let (r1, r2) = (&self.rels[rel1], &self.rels[rel2]);
        let (joininfo, other_relids) = if r1.joininfo.len() <= r2.joininfo.len() { (&r1.joininfo, r2.relids) } else { (&r2.joininfo, r1.relids) };
        joininfo.iter().any(|c| self.p.clauses[*c].required.meets(other_relids)) || (r1.has_eclass_joins && r2.has_eclass_joins && self.p.classes_join(r1.relids, r2.relids))
    }

    /// PG `have_join_order_restriction`.
    fn have_join_order_restriction(&mut self, st: &PlannerState, rel1: RelId, rel2: RelId) -> Result<bool> {
        let (r1, r2) = (&self.rels[rel1], &self.rels[rel2]);
        if r1.relids.meets(r2.direct_lateral_relids) || r2.relids.meets(r1.direct_lateral_relids) {
            return Ok(true);
        }
        let (relids1, relids2) = (r1.relids, r2.relids);
        if self.p.computed.iter().any(|c| relids1.within(c.at) && relids2.within(c.at)) {
            return Ok(true);
        }
        let result = self.p.specials.iter().filter(|s| s.kind != Kind::Full).any(|s| {
            (s.min_left.within(relids1) && s.min_right.within(relids2))
                || (s.min_left.within(relids2) && s.min_right.within(relids1))
                || (s.min_right.meets(relids1) && s.min_right.meets(relids2))
                || (s.min_left.meets(relids1) && s.min_left.meets(relids2))
        });
        Ok(result && !self.has_legal_joinclause(st, rel1)? && !self.has_legal_joinclause(st, rel2)?)
    }

    /// PG `has_join_restriction`.
    fn has_join_restriction(&self, rel: RelId) -> bool {
        let r = &self.rels[rel];
        // PG `relnode.c:733,922`: `lateral_referencers` is only populated on simple rels, always NULL on joinrels.
        let read_by = |id: u32| self.p.entry(id).is_some_and(|e| !e.read_by.minus(r.relids).is_empty());
        if !r.lateral_relids.is_empty() || (r.is_simple() && r.relids.iter().any(read_by)) {
            return true;
        }
        if self.p.computed.iter().any(|c| r.relids.within(c.at) && r.relids != c.at) {
            return true;
        }
        self.p.specials.iter().filter(|s| s.kind != Kind::Full).any(|s| {
            let done = s.min_left.within(r.relids) && s.min_right.within(r.relids);
            !done && (s.min_left.meets(r.relids) || s.min_right.meets(r.relids))
        })
    }

    /// PG `has_legal_joinclause`.
    fn has_legal_joinclause(&mut self, st: &PlannerState, rel: RelId) -> Result<bool> {
        for rel2 in self.initial_rels.clone() {
            let apart = !self.rels[rel].relids.meets(self.rels[rel2].relids);
            if apart && self.have_relevant_joinclause(rel, rel2) && self.join_is_legal(st, rel, rel2)?.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// For a FROM clause with many members (`geqo_threshold`), where PostgreSQL looks for an order by chance: always the
    /// join with the fewest rows next, one with a condition if there is any.
    pub(crate) fn join_greedily(&mut self, st: &mut PlannerState, mut left: Vec<RelId>, top: Relids) -> Result<RelId> {
        while left.len() > 1 {
            let mut best: Option<(f64, usize, usize, RelId)> = None;
            for forced in [false, true] {
                for i in 0..left.len() {
                    for j in i + 1..left.len() {
                        if !forced && !self.have_relevant_joinclause(left[i], left[j]) && !self.have_join_order_restriction(st, left[i], left[j])? {
                            continue;
                        }
                        let Some(rel) = self.make_join_rel(st, left[i], left[j], usize::MAX)? else { continue };
                        let rows = self.rels[rel].rows;
                        if best.is_none_or(|b| rows < b.0) {
                            best = Some((rows, i, j, rel));
                        }
                    }
                }
                if best.is_some() {
                    break;
                }
            }
            let Some((_, i, j, rel)) = best else { return Err(PgError::internal("failed to join all relations together")) };
            self.finish_join_rel(st, rel, top)?;
            left.remove(j);
            left[i] = rel;
        }
        left.first().copied().ok_or_else(|| PgError::internal("nothing to join"))
    }

    // -----------------------------------------------------------------------------------------
    // Partitions with partitions
    // -----------------------------------------------------------------------------------------

    /// PG `try_partitionwise_join`.
    fn try_partitionwise_join(&mut self, st: &mut PlannerState, rel1: RelId, rel2: RelId, joinrel: RelId, sjinfo: (&Special, Option<usize>), restrictlist: &[usize]) -> Result<()> {
        pgarbor_common::stack::check()?;
        if self.rels[joinrel].part_scheme.is_none() || self.rels[joinrel].nparts == Some(0) {
            return Ok(());
        }
        if !self.rels[rel1].is_partitioned() || !self.rels[rel2].is_partitioned() {
            return Ok(());
        }
        // When either input is completely empty (dummy), joining partition by partition only duplicates
        // `Result (One-Time Filter: false)` per partition; keep the single non-partitionwise join.
        if self.rels[rel1].is_dummy() || self.rels[rel2].is_dummy() {
            self.rels[joinrel].nparts = Some(0);
            return Ok(());
        }
        let Some(parts) = self.compute_partition_bounds(st, rel1, rel2, joinrel, sjinfo.0)? else {
            self.rels[joinrel].nparts = Some(0);
            return Ok(());
        };
        for (cnt_parts, (child_rel1, child_rel2)) in parts.into_iter().enumerate() {
            let empty = |s: &PlannerInfo, child: Option<RelId>| child.is_none_or(|c| s.rels[c].is_dummy());
            let (rel1_empty, rel2_empty) = (empty(self, child_rel1), empty(self, child_rel2));
            let skipped = match sjinfo.0.kind {
                Kind::Inner | Kind::Semi => rel1_empty || rel2_empty,
                Kind::Left | Kind::Anti => rel1_empty,
                Kind::Full => rel1_empty && rel2_empty,
            };
            if skipped {
                continue;
            }
            // A partition that was left out has no rel whose columns could be made NULL.
            let (Some(child_rel1), Some(child_rel2)) = (child_rel1, child_rel2) else {
                self.rels[joinrel].nparts = Some(0);
                return Ok(());
            };
            for (rel, child) in [(rel1, child_rel1), (rel2, child_rel2)] {
                if self.rels[rel].is_simple() && !self.rels[child].consider_partitionwise_join {
                    self.rels[joinrel].nparts = Some(0);
                    return Ok(());
                }
            }
            let child_joinrel = match self.rels[joinrel].part_rels[cnt_parts] {
                Some(child_joinrel) => child_joinrel,
                None => {
                    let child_joinrel = self.build_child_join_rel(st, child_rel1, child_rel2, joinrel, restrictlist, sjinfo.0)?;
                    self.rels[joinrel].part_rels[cnt_parts] = Some(child_joinrel);
                    child_joinrel
                }
            };
            let before = self.enter(child_joinrel);
            let done = self.populate_joinrel_with_paths(st, child_rel1, child_rel2, child_joinrel, sjinfo, restrictlist);
            self.leave(before);
            done?;
        }
        Ok(())
    }

    /// PG `compute_partition_bounds`: which partitions of the two rels are joined with each other. `None` if they cannot be
    /// joined part by part.
    fn compute_partition_bounds(&mut self, st: &PlannerState, rel1: RelId, rel2: RelId, joinrel: RelId, sjinfo: &Special) -> Result<Option<PartPairs>> {
        let (r1, r2) = (&self.rels[rel1], &self.rels[rel2]);
        if self.rels[joinrel].nparts.is_some() {
            if self.rels[joinrel].partbounds_merged {
                return Ok(Some(self.get_matching_part_pairs(joinrel, rel1, rel2)));
            }
            return Ok(Some(r1.part_rels.iter().copied().zip(r2.part_rels.iter().copied()).collect()));
        }
        let (Some(bounds1), Some(bounds2)) = (r1.boundinfo.clone(), r2.boundinfo.clone()) else { return Ok(None) };
        let (pairs, side): (PartPairs, _) = if !r1.partbounds_merged && !r2.partbounds_merged && r1.nparts == r2.nparts && bounds1.same_as(&bounds2) {
            (r1.part_rels.iter().copied().zip(r2.part_rels.iter().copied()).collect(), None)
        } else {
            // PG `partition_bounds_merge`.
            if !bounds1.mergeable(&bounds2) {
                return Ok(None);
            }
            let (Some(side1), Some(side2)) = (self.part_side(rel1), self.part_side(rel2)) else { return Ok(None) };
            let (keep1, keep2) = match sjinfo.kind {
                Kind::Inner | Kind::Semi => (false, false),
                Kind::Left | Kind::Anti => (true, false),
                Kind::Full => (true, true),
            };
            let Some((side, places)) = bounds1.merge_pair(st.ctx.env, &side1, &side2, keep1, keep2)? else { return Ok(None) };
            let child = |r: &super::pathnodes::RelOptInfo, place: Option<usize>| place.and_then(|p| r.part_rels.get(p).copied().flatten());
            (places.into_iter().map(|(a, b)| (child(r1, a), child(r2, b))).collect(), Some(Rc::new(side)))
        };
        let nparts = pairs.len();
        if nparts == 0 && side.is_some() {
            return Ok(None);
        }
        let r = &mut self.rels[joinrel];
        r.partbounds_merged = side.is_some();
        r.part_side = side;
        r.boundinfo = Some(bounds1);
        r.nparts = Some(nparts);
        r.part_rels = vec![None; nparts];
        Ok(Some(pairs))
    }

    /// The keys of the partitions of `rel` that are read.
    fn part_side(&self, rel: RelId) -> Option<Rc<crate::partprune::Side>> {
        let r = &self.rels[rel];
        if let Some(side) = &r.part_side {
            return Some(Rc::clone(side));
        }
        let live: Vec<usize> = r.part_rels.iter().enumerate().filter(|(_, p)| p.is_some()).map(|(i, _)| i).collect();
        r.boundinfo.as_ref().map(|b| Rc::new(b.side(0, 1, &live)))
    }

    /// PG `get_matching_part_pairs`.
    fn get_matching_part_pairs(&self, joinrel: RelId, rel1: RelId, rel2: RelId) -> PartPairs {
        // The child whose member of every range entry is that of the child of the join.
        let child_of = |rel: RelId, joined: RelId| {
            let of = self.rels[joined].child.as_ref()?;
            self.rels[rel].part_rels.iter().flatten().copied().find(|c| {
                self.rels[*c].child.as_ref().is_some_and(|c| {
                    c.translations.iter().all(|t| of.translations.iter().any(|o| o.entry() == t.entry())) && !c.translations.is_empty()
                })
            })
        };
        self.rels[joinrel].part_rels.iter().map(|joined| joined.map_or((None, None), |j| (child_of(rel1, j), child_of(rel2, j)))).collect()
    }
}

/// PG `init_dummy_sjinfo`.
pub(crate) fn init_dummy_sjinfo(left_relids: Relids, right_relids: Relids) -> Special {
    Special {
        kind: Kind::Inner,
        id: 0,
        min_left: left_relids,
        read_left: left_relids,
        min_right: right_relids,
        left: left_relids,
        right: right_relids,
        above_left: Relids::EMPTY,
        above_right: Relids::EMPTY,
        below_left: Relids::EMPTY,
        below_right: Relids::EMPTY,
        strict: false,
        unique: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{PlanContext, PlanOptions};
    use crate::logical::{LogicalNode, LogicalPlan, LogicalScan, ScanSource};
    use crate::optimizer::pathnodes::RelOptInfo;
    use crate::optimizer::pathnodes::RelOptKind;
    use std::rc::Rc;

    #[test]
    fn join_is_legal_rejects_outer_join_lateral_cycle() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let st = PlannerState::new(&ctx);
        let lp = Rc::new(LogicalPlan {
            node: LogicalNode::Scan(Box::new(LogicalScan {
                rt_index: 0,
                source: ScanSource::OneRow,
                quals: Vec::new(),
                policies: Vec::new(),
                with_rowid: false,
                system: Vec::new(),
                reads: None,
            })),
            vars: Vec::new(),
            out: Vec::new(),
            rels: Vec::new(),
            level: 0,
        });
        let p = Problem {
            level: 0,
            entries: Vec::new(),
            nulls: super::super::relids::NullSets::new(),
            base: Relids::one(1).with(2).with(3),
            outer: Relids::EMPTY,
            specials: vec![Special {
                kind: Kind::Left,
                id: 4,
                min_left: Relids::one(1),
                read_left: Relids::one(1),
                min_right: Relids::one(2),
                left: Relids::one(1),
                right: Relids::one(2),
                above_left: Relids::EMPTY,
                above_right: Relids::EMPTY,
                below_left: Relids::EMPTY,
                below_right: Relids::EMPTY,
                strict: false,
                unique: None,
            }],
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
            waiting: [Vec::new(), Vec::new(), Vec::new()],
            limits: (0, 0),
            shares: None,
            view: None,
        };
        let mut root = PlannerInfo::new(p, lp, &crate::paths::Goal::default());
        let r1 = root.add_rel(RelOptInfo::new(RelOptKind::Base, Relids::one(1), 1.0, 4.0));
        let mut r3_info = RelOptInfo::new(RelOptKind::Base, Relids::one(3), 1.0, 4.0);
        r3_info.lateral_relids = Relids::one(4);
        let r3 = root.add_rel(r3_info);
        assert!(root.join_is_legal(&st, r1, r3)?.is_none());
        Ok(())
    }

    #[test]
    fn has_join_restriction_ignores_read_by_on_joinrel() -> Result<()> {
        let lp = Rc::new(LogicalPlan {
            node: LogicalNode::Scan(Box::new(LogicalScan {
                rt_index: 0,
                source: ScanSource::OneRow,
                quals: Vec::new(),
                policies: Vec::new(),
                with_rowid: false,
                system: Vec::new(),
                reads: None,
            })),
            vars: Vec::new(),
            out: Vec::new(),
            rels: Vec::new(),
            level: 0,
        });
        let mk_entry = |read_by: Relids| {
            Some(super::super::initsplan::Entry {
                plan: (*lp).clone(),
                quals: Vec::new(),
                joins: Vec::new(),
                nulled_by: Relids::EMPTY,
                reads: Vec::new(),
                reads_directly: Relids::EMPTY,
                reads_all: Relids::EMPTY,
                read_by,
                rows: 1.0,
                node: None,
                others: Vec::new(),
                partial: Vec::new(),
                inherits: false,
            })
        };
        let p = Problem {
            level: 0,
            entries: vec![None, mk_entry(Relids::one(3)), mk_entry(Relids::EMPTY), mk_entry(Relids::EMPTY)],
            nulls: super::super::relids::NullSets::new(),
            base: Relids::one(1).with(2).with(3),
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
            waiting: [Vec::new(), Vec::new(), Vec::new()],
            limits: (0, 0),
            shares: None,
            view: None,
        };
        let mut root = PlannerInfo::new(p, lp, &crate::paths::Goal::default());
        let r1 = root.add_rel(RelOptInfo::new(RelOptKind::Base, Relids::one(1), 1.0, 4.0));
        let r12 = root.add_rel(RelOptInfo::new(RelOptKind::Join, Relids::one(1).with(2), 1.0, 8.0));
        assert!(root.has_join_restriction(r1));
        assert!(!root.has_join_restriction(r12));
        Ok(())
    }
}
