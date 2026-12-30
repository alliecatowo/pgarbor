//! Join implied equalities, equivalence-class predicates, and outer-join reconsideration.
//!
//! Split from `equivclass.rs` (ported from PostgreSQL's `src/backend/optimizer/path/equivclass.c`).
use std::rc::Rc;

use pgarbor_common::{Oid, Result};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_sql::predicate::strip_relabel;

use super::super::initsplan::{Clause, Kind, Problem, Special};
use super::super::relids::{NullSets, Relids};
use super::super::relnode;
use super::{match_collation, operation, same, Class, Facts, Member};
use crate::context::PlannerState;

#[derive(Clone, Copy)]
struct JoinEqScope { child: Option<usize>, id: usize, join: Relids, outer: Relids, inner: Relids }

impl Problem {
    /// The condition that compares two members of a class (PG `create_join_clause`).
    pub(super) fn compare(&mut self, st: &PlannerState, id: usize, op: Oid, pair: (usize, usize), for_all: bool) -> Option<usize> {
        let class = self.classes.get(id);
        let known = |k: &(usize, usize, bool)| k.2 == for_all && ((k.0, k.1) == pair || (k.1, k.0) == pair);
        if let Some((_, clause)) = class.derived.iter().find(|(k, _)| known(k)) {
            return Some(*clause);
        }
        let (a, b) = (class.members.get(pair.0)?.clone(), class.members.get(pair.1)?.clone());
        // A condition of the statement serves for itself where no other can take its place.
        // For partitionwise child EMs, PG `ec_search_clause_for_ems` (`equivclass.c:3899`) only
        // matches the exact child EMs, not a parent source clause in reversed operand order.
        if !for_all {
            let is_pw_child = a.relids.or(b.relids).iter().any(|r| crate::partitionwise::parent_outer_rows(self.level, r).is_some());
            let is_it = |c: &Clause| {
                c.operands().is_some_and(|(x, y)| (x == &a.expr && y == &b.expr) || (!is_pw_child && x == &b.expr && y == &a.expr))
            };
            if let Some(source) = class.sources.iter().find(|s| is_it(&self.clauses[**s])) {
                return Some(*source);
            }
        }
        let (collation, security) = (class.collation, class.security.0);
        let e = operation(st.ctx.env, op, collation, a.expr, b.expr)?;
        let mut clause = self.condition(st, e, a.relids.or(b.relids));
        clause.security = security;
        clause.made_for = for_all.then_some(id);
        (clause.left_class, clause.right_class) = (Some(id), Some(id));
        self.clauses.push(clause);
        let clause = self.clauses.len() - 1;
        self.classes.change(id).derived.push(((pair.0, pair.1, for_all), clause));
        Some(clause)
    }

    /// Child-rel variant of `compare` (PG `create_join_clause` with child EMs): caches per child `rel` so one child's
    /// derived operand order does not leak to a sibling child, while duplicating the parent clause's `serial`.
    pub(super) fn compare_for(&mut self, st: &PlannerState, child: Option<usize>, id: usize, op: Oid, pair: (usize, usize), for_all: bool) -> Option<usize> {
        let Some(child) = child else {
            return self.compare(st, id, op, pair, for_all);
        };
        let class = self.classes.get(id);
        let known = |k: &(usize, usize, usize, bool)| k.0 == child && k.3 == for_all && ((k.1, k.2) == pair || (k.2, k.1) == pair);
        if let Some((_, clause)) = class.derived_child.iter().find(|(k, _)| known(k)) {
            return Some(*clause);
        }
        let (a, b) = (class.members.get(pair.0)?.clone(), class.members.get(pair.1)?.clone());
        if !for_all {
            let is_it = |c: &Clause| c.operands().is_some_and(|(x, y)| (x == &a.expr && y == &b.expr) || (x == &b.expr && y == &a.expr));
            if let Some(source) = class.sources.iter().find(|s| is_it(&self.clauses[**s])) {
                return Some(*source);
            }
        }
        let (collation, security) = (class.collation, class.security.0);
        let parent_clause = self.compare(st, id, op, pair, for_all)?;
        let parent_serial = self.clauses[parent_clause].serial;
        let e = operation(st.ctx.env, op, collation, a.expr, b.expr)?;
        let mut clause = self.condition(st, e, a.relids.or(b.relids));
        clause.serial = parent_serial;
        clause.security = security;
        clause.made_for = for_all.then_some(id);
        (clause.left_class, clause.right_class) = (Some(id), Some(id));
        self.clauses.push(clause);
        let clause = self.clauses.len() - 1;
        self.classes.change(id).derived_child.push(((child, pair.0, pair.1, for_all), clause));
        Some(clause)
    }

    /// The equalities to check when `outer` and `inner` are joined to `join` (PG `generate_join_implied_equalities`).
    pub fn join_equalities(&mut self, st: &PlannerState, join: Relids, outer: Relids, inner: Relids, outer_join: bool) -> Vec<usize> {
        self.join_equalities_for(st, None, join, outer, inner, outer_join)
    }

    /// Same as `join_equalities`, scoped to child `RelId` when planning an inheritance/partition member.
    pub(crate) fn join_equalities_for(&mut self, st: &PlannerState, child: Option<usize>, join: Relids, outer: Relids, inner: Relids, outer_join: bool) -> Vec<usize> {
        let mut out = Vec::new();
        for id in self.classes.live.clone() {
            let class = self.classes.get(id);
            let touches = if outer_join { class.relids.meets(join) } else { class.relids.meets(outer) && class.relids.meets(inner) };
            if touches {
                self.class_equalities_for(st, JoinEqScope { child, id, join, outer, inner }, &mut out);
            }
        }
        out
    }

    /// The same for one class.
    pub fn class_equalities(&mut self, st: &PlannerState, id: usize, join: Relids, outer: Relids, inner: Relids, out: &mut Vec<usize>) {
        self.class_equalities_for(st, JoinEqScope { child: None, id, join, outer, inner }, out);
    }

    fn class_equalities_for(&mut self, st: &PlannerState, scope: JoinEqScope, out: &mut Vec<usize>) {
        let JoinEqScope { id, join, outer, inner, .. } = scope;
        let class = self.classes.get(id);
        if class.has_const || class.members.len() < 2 {
            return;
        }
        let from = out.len();
        if !class.broken && self.join_equalities_of(st, scope, out).is_none() {
            out.truncate(from);
            self.classes.change(id).broken = true;
        }
        if self.classes.get(id).broken {
            for source in &self.classes.get(id).sources {
                let named = self.clauses[*source].relids;
                if named.within(join) && !named.within(outer) && !named.within(inner) {
                    out.push(*source);
                }
            }
        }
    }

    /// `None` if there is no operator for a pair of members that has to be compared.
    fn join_equalities_of(&mut self, st: &PlannerState, scope: JoinEqScope, out: &mut Vec<usize>) -> Option<()> {
        let JoinEqScope { child, id, join, outer, inner } = scope;
        // PG `equivclass.c:1796`: only plain Vars (possibly relabeled) earn the Var score bonus;
        // a PlaceHolderVar (`Computed`) is not a Var, so base columns beat lateral PHVs.
        let is_plain_var = |e: &BoundExpr| match &strip_relabel(e).kind {
            ExprKind::Column(c) => self.computed(NullSets::entry(c.rt_index), c.attnum).is_none(),
            _ => false,
        };
        let members: Vec<(Relids, Oid, bool)> = self.classes.get(id).members.iter().map(|m| (m.relids, m.ty, is_plain_var(&m.expr))).collect();
        let (mut outers, mut inners, mut others) = (Vec::new(), Vec::new(), Vec::new());
        let gone = self.not_passed_on(outer).or(self.not_passed_on(inner));
        for (i, m) in members.iter().enumerate().filter(|(_, m)| m.0.within(join) && !m.0.meets(gone)) {
            if m.0.within(outer) {
                outers.push(i);
            } else if m.0.within(inner) {
                inners.push(i);
            } else if child.is_some() && m.0.meets(inner) {
                // PG `equivclass.c:2918` (`add_child_rel_equivalences`): multi-rel EC members mentioning the parent
                // rel have no child EC member, so they are not pushed into a child's parameterized scan info.
                continue;
            } else {
                others.push(i);
            }
        }
        if !outers.is_empty() && !inners.is_empty() {
            let mut best: Option<(u32, Oid, usize, usize)> = None;
            'search: for &o in &outers {
                for &i in &inners {
                    let Some(op) = self.equality(st, id, members[o].1, members[i].1) else { continue };
                    let hashes = self.ops.facts(st, op).is_some_and(|f| f.hashes);
                    let score = u32::from(members[o].2) + u32::from(members[i].2) + u32::from(hashes);
                    if best.is_none_or(|b| score > b.0) {
                        best = Some((score, op, o, i));
                        if score == 3 {
                            break 'search;
                        }
                    }
                }
            }
            let (_, op, o, i) = best?;
            out.push(self.compare_for(st, child, id, op, (o, i), true)?);
        }
        if !others.is_empty() {
            others.extend(outers.first().or(inners.first()));
            for pair in others.windows(2) {
                let op = self.equality(st, id, members[pair[0]].1, members[pair[1]].1)?;
                // PG `equivclass.c:1882`: newly-computable cross-side clauses are not redundant (`parent_ec = NULL`),
                // so reuse matching `ec_sources` clauses and preserve original operand order.
                out.push(self.compare_for(st, child, id, op, (pair[0], pair[1]), false)?);
            }
        }
        Some(())
    }

    /// The entries of `rel` that are on the right side of a semijoin done in it. Their columns are not in its rows, so
    /// no condition above can read them: the semijoin's own condition made them equal to ones that are.
    pub(in crate::optimizer) fn not_passed_on(&self, rel: Relids) -> Relids {
        let done = self.specials.iter().filter(|s| {
            s.kind == Kind::Semi && s.min_left.within(rel) && s.min_right.within(rel) && !rel.within(s.right)
        });
        done.fold(Relids::EMPTY, |all, s| all.or(s.right))
    }

    /// Conditions that compare an expression of `entry` for which `wanted` holds with members of other entries (PG
    /// `generate_implied_equalities_for_column`).
    pub fn column_equalities(&mut self, st: &PlannerState, entry: u32, banned: Relids, wanted: &dyn Fn(&BoundExpr, Oid, &Class) -> bool) -> Vec<usize> {
        self.column_equalities_for(st, None, entry, banned, wanted)
    }

    /// Same as `column_equalities`, scoped to child `RelId` when planning an inheritance/partition member.
    pub(crate) fn column_equalities_for(&mut self, st: &PlannerState, child: Option<usize>, entry: u32, banned: Relids, wanted: &dyn Fn(&BoundExpr, Oid, &Class) -> bool) -> Vec<usize> {
        let own = Relids::one(entry);
        // A column of a semijoin's right side that is inside the right side of another is in no row `entry` can join.
        let semi = || self.specials.iter().filter(|s| s.kind == Kind::Semi && !s.right.has(entry));
        let nested = semi().filter(|inner| semi().any(|outer| inner.right != outer.right && inner.right.within(outer.right)));
        let banned = nested.fold(banned, |all, s| all.or(s.right));
        let mut out = Vec::new();
        for id in self.classes.live.clone() {
            let class = self.classes.get(id);
            if class.has_const || class.members.len() < 2 || !class.relids.has(entry) {
                continue;
            }
            let Some(at) = class.members.iter().position(|m| m.relids == own && wanted(&m.expr, m.ty, class)) else { continue };
            let others: Vec<(usize, Oid)> = class.members.iter().enumerate().filter(|(_, m)| !m.relids.meets(own) && !m.relids.meets(banned)).map(|(i, m)| (i, m.ty)).collect();
            let ty = class.members[at].ty;
            for (other, other_ty) in others {
                if let Some(op) = self.equality(st, id, ty, other_ty) {
                    out.extend(self.compare_for(st, child, id, op, (at, other), true));
                }
            }
            if !out.is_empty() {
                break;
            }
        }
        out
    }

    /// PG `exprs_known_equal`: two values that no outer join has made NULL are equal in every row, by `opfamily`.
    pub fn exprs_known_equal(&self, item1: &BoundExpr, item2: &BoundExpr, opfamily: Oid) -> bool {
        self.classes.each().filter(|(_, c)| c.families.contains(&opfamily)).any(|(_, c)| {
            let has = |item: &BoundExpr| c.members.iter().any(|m| relnode::equal(&m.expr, item));
            has(item1) && has(item2)
        })
    }

    /// Whether some class compares `a` with `b` (PG `have_relevant_eclass_joinclause`).
    pub fn classes_join(&self, a: Relids, b: Relids) -> bool {
        self.classes.each().any(|(_, c)| c.members.len() > 1 && c.relids.meets(a) && c.relids.meets(b))
    }

    /// Whether some class compares `a` with anything else (PG `has_relevant_eclass_joinclause`).
    pub fn classes_leave(&self, a: Relids) -> bool {
        self.classes.each().any(|(_, c)| c.members.len() > 1 && c.relids.meets(a) && !c.relids.within(a))
    }

    /// PG `eclass_useful_for_merging`.
    pub fn useful_for_merging(&self, id: usize, rel: Relids) -> bool {
        let c = self.classes.get(id);
        !c.has_const && c.members.len() > 1 && !c.relids.within(rel) && c.members.iter().any(|m| !m.relids.meets(rel))
    }

    // -----------------------------------------------------------------------------------------
    // Conditions of outer joins
    // -----------------------------------------------------------------------------------------

    /// If the kept side of an outer join condition is a constant, so is the other side as far as the join looks at it
    /// (PG `reconsider_outer_join_clauses`).
    pub(in crate::optimizer) fn reconsider_waiting(&mut self, st: &PlannerState) -> Result<()> {
        loop {
            let mut found = false;
            for side in 0..3 {
                for (id, special) in std::mem::take(&mut self.waiting[side]) {
                    let settled = if side == 2 { self.reconsider_full(st, id, &special)? } else { self.reconsider_left(st, id, &special, side == 0)? };
                    if !settled {
                        self.waiting[side].push((id, special));
                        continue;
                    }
                    found = true;
                    // A version of a condition of joins that change places may be checked where a row already has its
                    // NULLs and nothing else says so, so it stays, as a condition that leaves out no further rows (PG
                    // 18.7).
                    if self.clauses[id].has_clone || self.clauses[id].is_clone {
                        self.clauses[id].selectivity = Some(1.0);
                        self.assign_known(id)?;
                        continue;
                    }
                    // The join still has a condition, so that it does not look like one without.
                    let old = self.clauses[id].clone();
                    let mut clause = self.condition(st, BoundExpr::bool_const(true), old.required);
                    (clause.filters, clause.security) = (old.filters, 0);
                    (clause.has_clone, clause.is_clone) = (old.has_clone, old.is_clone);
                    (clause.incompatible, clause.outer) = (old.incompatible, old.outer);
                    self.assign(clause)?;
                }
            }
            if !found {
                break;
            }
        }
        for side in 0..3 {
            for (id, _) in std::mem::take(&mut self.waiting[side]) {
                self.assign_known(id)?;
            }
        }
        Ok(())
    }

    /// The first part of the FROM clause that lies within `within`.
    fn domain_in(&self, within: Relids) -> usize {
        self.domains.iter().position(|d| d.within(within)).unwrap_or(0)
    }

    /// `e = c` for each constant of `class`. Whether one of them could be used.
    fn equate_with_constants(&mut self, st: &PlannerState, class: usize, e: &BoundExpr, ty: Oid, side: Relids) -> Result<bool> {
        let relids = self.relids(e);
        let c = self.classes.get(class);
        let (collation, security) = (c.collation, c.security.0);
        let constants: Vec<Member> = c.members.iter().filter(|m| m.constant).cloned().collect();
        let mut used = false;
        for m in constants {
            let Some(op) = self.equality(st, class, ty, m.ty) else { continue };
            let Some(new) = operation(st.ctx.env, op, collation, e.clone(), m.expr) else { continue };
            let mut clause = self.condition(st, new, relids);
            clause.security = security;
            let domain = self.domain_in(side);
            used |= self.equate(st, clause, domain)?.is_none();
        }
        Ok(used)
    }

    fn matching_class(&self, clause: &Clause, holds: &dyn Fn(&Member) -> bool) -> Option<(usize, usize)> {
        let ExprKind::Op(o) = &clause.expr.kind else { return None };
        let key_coll = match_collation(o);
        self.classes.each().find_map(|(id, c)| {
            let fits = c.has_const && c.match_collation == key_coll && c.families == clause.families;
            let at = c.members.iter().position(holds);
            at.filter(|_| fits).map(|at| (id, at))
        })
    }

    fn operand_types(&mut self, st: &PlannerState, clause: &Clause) -> Option<Rc<Facts>> {
        match &clause.expr.kind {
            ExprKind::Op(o) => self.ops.facts(st, o.op.op),
            _ => None,
        }
    }

    fn reconsider_left(&mut self, st: &PlannerState, id: usize, special: &Special, kept_on_left: bool) -> Result<bool> {
        let clause = self.clauses[id].clone();
        let (Some(facts), Some((a, b))) = (self.operand_types(st, &clause), clause.operands()) else { return Ok(false) };
        let (kept, other, ty) = if kept_on_left { (a, b, facts.right) } else { (b, a, facts.left) };
        let Some((class, _)) = self.matching_class(&clause, &|m| same(&m.expr, kept)) else { return Ok(false) };
        self.equate_with_constants(st, class, other, ty, special.right)
    }

    fn reconsider_full(&mut self, st: &PlannerState, id: usize, special: &Special) -> Result<bool> {
        let clause = self.clauses[id].clone();
        let (Some(facts), Some((a, b))) = (self.operand_types(st, &clause), clause.operands()) else { return Ok(false) };
        let ExprKind::Op(o) = &clause.expr.kind else { return Ok(false) };
        let key_coll = match_collation(o);
        let own = Relids::one(special.id);
        let mut merged = Vec::new();
        for (class, c) in self.classes.each() {
            for (at, m) in c.members.iter().enumerate() {
                if let ExprKind::Coalesce(args) = &strip_relabel(&m.expr).kind
                    && let [x, y] = args.as_slice() {
                        merged.push((class, at, x.clone(), y.clone()));
                    }
            }
        }
        for (class, at, x, y) in merged {
            let (x, y) = (self.renull(x, None, Relids::EMPTY, own)?, self.renull(y, None, Relids::EMPTY, own)?);
            if !(same(&x, a) && same(&y, b)) {
                continue;
            }
            let c = self.classes.get(class);
            // The constant of another equality would not drop the same rows.
            if !c.has_const || c.match_collation != key_coll || c.families != clause.families {
                continue;
            }
            let left = self.equate_with_constants(st, class, a, facts.left, special.left)?;
            let right = self.equate_with_constants(st, class, b, facts.right, special.right)?;
            if left && right {
                self.classes.change(class).members.remove(at);
                return Ok(true);
            }
            return Ok(false);
        }
        Ok(false)
    }
}
