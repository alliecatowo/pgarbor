//! Ported from PostgreSQL's `src/backend/optimizer/path/pathkeys.c` under the PostgreSQL License (THIRD_PARTY_NOTICES.md).
//!
//! The orders that paths have, and those that are of use.
use std::rc::Rc;

use pgarbor_catalog::index_am;
use pgarbor_common::{Oid, Result};

use super::initsplan::Problem;
use super::pathnode::{compare_fractional_path_costs, compare_path_costs, CostSelector};
use super::pathnodes::{JoinType, Path, PathKey, PlannerInfo, RelId, RelOptInfo};
use super::relids::Relids;
use crate::context::PlannerState;
use crate::plan::SortKeySpec;

/// PG `pathkeys_contained_in`: rows sorted by `keys2` are sorted by `keys1`.
pub(crate) fn pathkeys_contained_in(keys1: &[PathKey], keys2: &[PathKey]) -> bool {
    keys2.starts_with(keys1)
}

/// PG `pathkeys_count_contained_in`: also how many of the first keys are the same.
pub(crate) fn pathkeys_count_contained_in(keys1: &[PathKey], keys2: &[PathKey]) -> (bool, usize) {
    let common = keys1.iter().zip(keys2).take_while(|(a, b)| a == b).count();
    (common == keys1.len(), common)
}

/// PG `get_cheapest_path_for_pathkeys`.
pub(crate) fn get_cheapest_path_for_pathkeys(paths: &[Rc<Path>], pathkeys: &[PathKey], required_outer: Relids, cost_criterion: CostSelector, require_parallel_safe: bool) -> Option<Rc<Path>> {
    let mut matched_path: Option<&Rc<Path>> = None;
    for path in paths {
        if require_parallel_safe && !path.parallel_safe {
            continue;
        }
        if matched_path.is_some_and(|m| compare_path_costs(m, path, cost_criterion).is_le()) {
            continue;
        }
        if pathkeys_contained_in(pathkeys, &path.pathkeys) && path.required_outer.within(required_outer) {
            matched_path = Some(path);
        }
    }
    matched_path.cloned()
}

/// PG `get_cheapest_fractional_path_for_pathkeys`.
pub(crate) fn get_cheapest_fractional_path_for_pathkeys(paths: &[Rc<Path>], pathkeys: &[PathKey], required_outer: Relids, fraction: f64) -> Option<Rc<Path>> {
    let mut matched_path: Option<&Rc<Path>> = None;
    for path in paths {
        if matched_path.is_some_and(|m| compare_fractional_path_costs(m, path, fraction).is_le()) {
            continue;
        }
        if pathkeys_contained_in(pathkeys, &path.pathkeys) && path.required_outer.within(required_outer) {
            matched_path = Some(path);
        }
    }
    matched_path.cloned()
}

/// PG `get_cheapest_parallel_safe_total_inner`.
pub(crate) fn get_cheapest_parallel_safe_total_inner(paths: &[Rc<Path>]) -> Option<Rc<Path>> {
    paths.iter().find(|p| p.parallel_safe && p.required_outer.is_empty()).cloned()
}

impl PlannerInfo {
    /// PG `build_join_pathkeys`.
    pub(crate) fn build_join_pathkeys(&self, joinrel: RelId, jointype: JoinType, outer_pathkeys: &[PathKey]) -> Vec<PathKey> {
        if matches!(jointype, JoinType::Full | JoinType::Right | JoinType::RightSemi | JoinType::RightAnti) {
            return Vec::new();
        }
        self.truncate_useless_pathkeys(&self.rels[joinrel], outer_pathkeys)
    }

    /// The classes of the operands of `clause` for these sides, the outer one first (`outer_ec`, `inner_ec`).
    pub(crate) fn mergeclause_classes(&self, clause: usize, outer: Relids, inner: Relids) -> (usize, usize) {
        let c = &self.p.clauses[clause];
        let of = |class: Option<usize>| class.map_or(usize::MAX, |id| self.p.classes.known(id));
        let (left, right) = (of(c.left_class), of(c.right_class));
        if c.sides(outer, inner) == Some(false) { (right, left) } else { (left, right) }
    }

    /// PG `find_mergeclauses_for_outer_pathkeys`.
    pub(crate) fn find_mergeclauses_for_outer_pathkeys(&self, pathkeys: &[PathKey], restrictinfos: &[usize], outer: Relids, inner: Relids) -> Vec<usize> {
        let mut mergeclauses = Vec::new();
        for pathkey in pathkeys {
            let before = mergeclauses.len();
            mergeclauses.extend(restrictinfos.iter().copied().filter(|c| self.mergeclause_classes(*c, outer, inner).0 == pathkey.class));
            if mergeclauses.len() == before {
                break;
            }
        }
        mergeclauses
    }

    /// PG `select_outer_pathkeys_for_merge`.
    pub(crate) fn select_outer_pathkeys_for_merge(&self, mergeclauses: &[usize], joinrel: Relids, outer: Relids, inner: Relids) -> Vec<PathKey> {
        let mut ecs: Vec<(usize, i64)> = Vec::new();
        for c in mergeclauses {
            let oeclass = self.mergeclause_classes(*c, outer, inner).0;
            if !ecs.iter().any(|(known, _)| *known == oeclass) {
                let score = self.p.classes.get(oeclass).members.iter().filter(|m| !m.constant && !m.relids.meets(joinrel)).count();
                ecs.push((oeclass, score as i64));
            }
        }
        let mut pathkeys = Vec::new();
        if !self.query_pathkeys.is_empty() {
            let matches = self.query_pathkeys.iter().take_while(|k| ecs.iter().any(|(c, _)| *c == k.class)).count();
            if matches == self.query_pathkeys.len() {
                pathkeys = self.query_pathkeys.clone();
                for (class, score) in &mut ecs {
                    if pathkeys.iter().any(|k| k.class == *class) {
                        *score = -1;
                    }
                }
            } else if matches == mergeclauses.len() {
                return self.query_pathkeys[..matches].to_vec();
            }
        }
        loop {
            let mut best: Option<usize> = None;
            for (i, (_, score)) in ecs.iter().enumerate() {
                if *score >= 0 && best.is_none_or(|b| *score > ecs[b].1) {
                    best = Some(i);
                }
            }
            let Some(best) = best else { return pathkeys };
            ecs[best].1 = -1;
            let class = ecs[best].0;
            let family = self.p.classes.get(class).families.first().copied().unwrap_or_default();
            pathkeys.push(PathKey { class, family, descending: false, nulls_first: false });
        }
    }

    /// PG `make_inner_pathkeys_for_merge`.
    pub(crate) fn make_inner_pathkeys_for_merge(&self, mergeclauses: &[usize], outer_pathkeys: &[PathKey], outer: Relids, inner: Relids) -> Vec<PathKey> {
        let mut pathkeys: Vec<PathKey> = Vec::new();
        for c in mergeclauses {
            let (oeclass, ieclass) = self.mergeclause_classes(*c, outer, inner);
            let Some(key) = outer_pathkeys.iter().find(|k| k.class == oeclass) else { break };
            let pathkey = PathKey { class: ieclass, ..*key };
            if !self.p.is_redundant(&pathkey, &pathkeys) {
                pathkeys.push(pathkey);
            }
        }
        pathkeys
    }

    /// PG `trim_mergeclauses_for_inner_pathkeys`.
    pub(crate) fn trim_mergeclauses_for_inner_pathkeys(&self, mergeclauses: &[usize], pathkeys: &[PathKey], outer: Relids, inner: Relids) -> Vec<usize> {
        let mut new_mergeclauses = Vec::new();
        let (mut at, mut matched_pathkey) = (0, false);
        for c in mergeclauses {
            let clause_ec = self.mergeclause_classes(*c, outer, inner).1;
            if pathkeys.get(at).is_none_or(|k| k.class != clause_ec) {
                if !matched_pathkey {
                    break;
                }
                (at, matched_pathkey) = (at + 1, false);
                if pathkeys.get(at).is_none_or(|k| k.class != clause_ec) {
                    break;
                }
            }
            new_mergeclauses.push(*c);
            matched_pathkey = true;
        }
        new_mergeclauses
    }

    /// PG `pathkeys_useful_for_merging`.
    fn pathkeys_useful_for_merging(&self, rel: &RelOptInfo, pathkeys: &[PathKey]) -> usize {
        // `right_merge_direction`.
        let right_merge_direction = |k: &PathKey| match self.query_pathkeys.iter().find(|q| q.class == k.class && q.family == k.family) {
            Some(q) => q.descending == k.descending,
            None => !k.descending,
        };
        let matched = |k: &PathKey| {
            let of_class = rel.has_eclass_joins && self.p.useful_for_merging(k.class, rel.relids);
            of_class
                || rel.joininfo.iter().map(|c| &self.p.clauses[*c]).any(|c| {
                    let is = |class: Option<usize>| class.is_some_and(|id| self.p.classes.known(id) == k.class);
                    !c.families.is_empty() && (is(c.left_class) || is(c.right_class))
                })
        };
        pathkeys.iter().take_while(|k| right_merge_direction(k) && matched(k)).count()
    }

    /// PG `pathkeys_useful_for_ordering`.
    fn pathkeys_useful_for_ordering(&self, pathkeys: &[PathKey]) -> usize {
        pathkeys_count_contained_in(&self.query_pathkeys, pathkeys).1
    }

    /// PG `pathkeys_useful_for_grouping` and `pathkeys_useful_for_distinct`.
    fn pathkeys_useful_for_grouping(&self, pathkeys: &[PathKey]) -> usize {
        if !self.any_sequence {
            return 0;
        }
        pathkeys.iter().take_while(|k| self.query_pathkeys.iter().any(|q| q.class == k.class)).count()
    }

    /// PG `truncate_useless_pathkeys`.
    pub(crate) fn truncate_useless_pathkeys(&self, rel: &RelOptInfo, pathkeys: &[PathKey]) -> Vec<PathKey> {
        let nuseful = self.pathkeys_useful_for_merging(rel, pathkeys).max(self.pathkeys_useful_for_ordering(pathkeys)).max(self.pathkeys_useful_for_grouping(pathkeys));
        pathkeys[..nuseful].to_vec()
    }
}

/// The family of the default btree order of a type, and the operand type of its operators.
fn default_order(st: &PlannerState, ty: Oid) -> Option<(Oid, Oid)> {
    let env = st.ctx.env;
    let class = index_am::default_opclass(env, ty, pgarbor_catalog::model::IndexMethod::Btree)?;
    Some((index_am::opclass_family(env, class)?, env.opclass_info(class)?.input_type))
}

impl Problem {
    /// The key for rows sorted by `spec`. Without `create`, only if its expression is equal to something.
    pub fn key(&mut self, st: &PlannerState, spec: &SortKeySpec, create: bool) -> Result<Option<PathKey>> {
        const LESS: i16 = 1;
        let env = st.ctx.env;
        let of = match &spec.using_op {
            None => default_order(st, spec.expr.ty.oid),
            Some(op) => {
                let strategy = if spec.descending { 5 } else { LESS };
                let family = env.families_of(op.op, 403, strategy).first().copied();
                family.zip(env.operator_info(op.op).map(|o| o.left))
            }
        };
        let Some((family, ty)) = of else { return Ok(None) };
        let Some(families) = self.ops.equality(env, family, ty, ty).and_then(|op| self.ops.facts(st, op)).map(|f| f.families.clone()) else {
            return Ok(None);
        };
        if families.is_empty() {
            return Ok(None);
        }
        // The expression says what the executor sorts by.
        let collation = super::createplan::collation_of(&spec.expr);
        let class = match self.find_class(&spec.expr, ty, &families, collation) {
            Some(class) => class,
            None if create => self.class_of(&spec.expr, ty, &families, collation),
            None => return Ok(None),
        };
        Ok(Some(PathKey { class, family, descending: spec.descending, nulls_first: spec.nulls_first }))
    }

    /// Whether rows sorted by `before` are sorted by `key` as well (PG `pathkey_is_redundant`).
    pub fn is_redundant(&self, key: &PathKey, before: &[PathKey]) -> bool {
        self.classes.get(key.class).has_const || before.iter().any(|k| k.class == key.class)
    }

    /// The keys of an order that is there anyway, as far as anything knows their expressions.
    pub fn known_keys(&mut self, st: &PlannerState, order: &[SortKeySpec]) -> Result<Vec<PathKey>> {
        let mut out = Vec::with_capacity(order.len());
        for spec in order {
            let Some(key) = self.key(st, spec, false)? else { break };
            if !self.is_redundant(&key, &out) {
                out.push(key);
            }
        }
        Ok(out)
    }
}
