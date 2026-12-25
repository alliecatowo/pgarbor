//! The search for the best order and the best methods to join the members of a FROM clause (PG `joinrels.c`,
//! `joinpath.c`): all sets of two members first, then all sets of three from these, and so on.
use std::collections::HashMap;
use std::rc::Rc;

use pgarbor_common::{PgError, Result};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::Datum;

use super::paths::{compare_costs, Joined, Key, Match, Path, Rel, Unique, What};
use super::problem::{Group, Kind, Problem, Special};
use super::relids::Relids;
use super::sizes::Partners;
use crate::context::PlannerState;
use crate::join_cost::Span;
use crate::join_cost::{hash_table, hashed, merged, nested, remembered, Input, InnerRows, Pairs};
use crate::join_size;
use crate::logical::LogicalPlan;
use crate::plan::JoinType;
use crate::pushdown::is_volatile;
use crate::relstats::clamp_rows;
use crate::scan_cost::{Cost, SortSize};
pub(crate) struct Search {
    pub p: Problem,
    pub from: Rc<LogicalPlan>,
    pub rels: Vec<Rel>,
    pub at: HashMap<Relids, usize>,
    /// The order the rows are wanted in, or grouped by, if `any_order`.
    pub keys: Vec<Key>,
    pub any_order: bool,
    pub first_rows: bool,
    /// The relations that the search in progress combines (PG `initial_rels`).
    initial: Vec<usize>,
    /// Rows of joined members for one set of outer rows.
    rows_by_needs: HashMap<(Relids, Relids), f64>,
    unique_by: HashMap<(Relids, Relids), bool>,
    /// How far a merge join by a first key reads each input, and how full a hash bucket of a key gets: estimated once
    /// for each condition, way round and size (PG keeps both in the `RestrictInfo`).
    spans: HashMap<(usize, bool, u8), [Span; 2]>,
    buckets: HashMap<(usize, bool, u64, u64), f64>,
}

/// What all ways to join two sets of members have in common (PG `JoinPathExtraData`).
struct Extra<'e> {
    special: &'e Special,
    clauses: &'e [usize],
    merge: Vec<usize>,
    unique: bool,
    partners: Option<(f64, f64)>,
    sources: Relids,
}

fn is_false(e: &BoundExpr) -> bool {
    matches!(&e.kind, ExprKind::Const(v) if !matches!(v, Datum::Bool(true)))
}

impl Search {
    pub fn new(p: Problem, from: Rc<LogicalPlan>, first_rows: bool) -> Search {
        Search {
            p,
            from,
            rels: Vec::new(),
            at: HashMap::new(),
            keys: Vec::new(),
            any_order: false,
            first_rows,
            initial: Vec::new(),
            rows_by_needs: HashMap::new(),
            unique_by: HashMap::new(),
            spans: HashMap::new(),
            buckets: HashMap::new(),
        }
    }

    /// Join what `groups` names (PG `make_rel_from_joinlist`).
    pub fn join_all(&mut self, st: &mut PlannerState, groups: &[Group]) -> Result<usize> {
        pgarbor_common::stack::check()?;
        let mut initial = Vec::with_capacity(groups.len());
        for g in groups {
            initial.push(match g {
                Group::Entry(id) => *self.at.get(&Relids::one(*id)).ok_or_else(|| PgError::internal("a range entry has no paths"))?,
                Group::Of(inner) => self.join_all(st, inner)?,
            });
        }
        self.initial.clone_from(&initial);
        match initial.as_slice() {
            [] => Err(PgError::internal("nothing to join")),
            [one] => Ok(*one),
            // PostgreSQL's genetic search (`geqo`) picks an order by chance; here the cheapest next join is taken.
            _ if initial.len() >= st.ctx.options.geqo_threshold.max(2) => self.join_greedily(st, initial),
            _ => self.join_levels(st, initial),
        }
    }

    /// PG `standard_join_search`.
    fn join_levels(&mut self, st: &mut PlannerState, initial: Vec<usize>) -> Result<usize> {
        let count = initial.len();
        let mut levels: Vec<Vec<usize>> = vec![Vec::new(), initial];
        for level in 2..=count {
            let found = self.join_level(st, &levels, level)?;
            for rel in &found {
                self.rels[*rel].settle();
            }
            levels.push(found);
        }
        levels.pop().and_then(|l| l.first().copied()).ok_or_else(|| PgError::internal(format!("failed to build any {count}-way joins")))
    }

    fn join_level(&mut self, st: &mut PlannerState, levels: &[Vec<usize>], level: usize) -> Result<Vec<usize>> {
        let mut found = Vec::new();
        let initial = &levels[1];
        let from = |same: bool, i: usize| if same { i + 1 } else { 0 };
        for (i, &old) in levels[level - 1].iter().enumerate() {
            let restricted = self.has_joins(old);
            for &other in &initial[from(level == 2 && restricted, i)..] {
                if !self.rels[old].relids.meets(self.rels[other].relids) && (!restricted || self.belong_together(st, old, other, initial)?) {
                    self.join(st, old, other, &mut found)?;
                }
            }
        }
        for k in 2..=level / 2 {
            let other = level - k;
            for (i, &old) in levels[k].iter().enumerate() {
                if !self.has_joins(old) {
                    continue;
                }
                for &new in &levels[other][from(k == other, i)..] {
                    if !self.rels[old].relids.meets(self.rels[new].relids) && self.belong_together(st, old, new, initial)? {
                        self.join(st, old, new, &mut found)?;
                    }
                }
            }
        }
        if found.is_empty() {
            for &old in &levels[level - 1] {
                for &other in initial {
                    if !self.rels[old].relids.meets(self.rels[other].relids) {
                        self.join(st, old, other, &mut found)?;
                    }
                }
            }
        }
        Ok(found)
    }

    /// For long lists: always the join with the fewest rows next, one with a condition if there is any.
    fn join_greedily(&mut self, st: &mut PlannerState, mut left: Vec<usize>) -> Result<usize> {
        let initial = left.clone();
        while left.len() > 1 {
            let mut best: Option<(bool, f64, usize, usize, usize)> = None;
            for forced in [false, true] {
                for i in 0..left.len() {
                    for j in i + 1..left.len() {
                        if !forced && !self.belong_together(st, left[i], left[j], &initial)? {
                            continue;
                        }
                        let mut found = Vec::new();
                        self.join(st, left[i], left[j], &mut found)?;
                        let both = self.rels[left[i]].relids.or(self.rels[left[j]].relids);
                        let Some(rel) = found.first().copied().or_else(|| self.at.iter().find(|(r, _)| r.and(self.p.base) == both.and(self.p.base)).map(|(_, id)| *id)) else {
                            continue;
                        };
                        let rows = self.rels[rel].rows;
                        if best.is_none_or(|b| rows < b.1) {
                            best = Some((forced, rows, i, j, rel));
                        }
                    }
                }
                if best.is_some() {
                    break;
                }
            }
            let Some((_, _, i, j, rel)) = best else { return Err(PgError::internal("failed to join all relations together")) };
            self.rels[rel].settle();
            left.remove(j);
            left[i] = rel;
        }
        left.first().copied().ok_or_else(|| PgError::internal("nothing to join"))
    }

    // -----------------------------------------------------------------------------------------
    // Which joins are possible
    // -----------------------------------------------------------------------------------------

    fn has_joins(&self, rel: usize) -> bool {
        let r = &self.rels[rel];
        !r.joins.is_empty() || r.class_joins || self.is_restricted(r)
    }

    /// PG `has_join_restriction`.
    fn is_restricted(&self, r: &Rel) -> bool {
        if !r.reads.is_empty() || r.relids.iter().any(|id| self.p.entry(id).is_some_and(|e| !e.read_by.minus(r.relids).is_empty())) {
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

    fn belong_together(&mut self, st: &mut PlannerState, a: usize, b: usize, initial: &[usize]) -> Result<bool> {
        Ok(self.have_clause(a, b) || self.have_order(st, a, b, initial)?)
    }

    /// PG `have_relevant_joinclause`.
    fn have_clause(&self, a: usize, b: usize) -> bool {
        let (a, b) = (&self.rels[a], &self.rels[b]);
        let (joins, other) = if a.joins.len() <= b.joins.len() { (&a.joins, b.relids) } else { (&b.joins, a.relids) };
        joins.iter().any(|c| self.p.clauses[*c].required.meets(other)) || (a.class_joins && b.class_joins && self.p.classes_join(a.relids, b.relids))
    }

    /// PG `have_join_order_restriction`.
    fn have_order(&mut self, st: &mut PlannerState, a: usize, b: usize, initial: &[usize]) -> Result<bool> {
        let (x, y) = (&self.rels[a], &self.rels[b]);
        if x.relids.meets(y.reads_directly) || y.relids.meets(x.reads_directly) {
            return Ok(true);
        }
        let (x, y) = (x.relids, y.relids);
        if self.p.computed.iter().any(|c| x.within(c.at) && y.within(c.at)) {
            return Ok(true);
        }
        let ordered = self.p.specials.iter().filter(|s| s.kind != Kind::Full).any(|s| {
            (s.min_left.within(x) && s.min_right.within(y))
                || (s.min_left.within(y) && s.min_right.within(x))
                || (s.min_right.meets(x) && s.min_right.meets(y))
                || (s.min_left.meets(x) && s.min_left.meets(y))
        });
        Ok(ordered && !self.has_legal_clause(st, a, initial)? && !self.has_legal_clause(st, b, initial)?)
    }

    fn has_legal_clause(&mut self, st: &mut PlannerState, rel: usize, initial: &[usize]) -> Result<bool> {
        for &other in initial {
            let apart = !self.rels[rel].relids.meets(self.rels[other].relids);
            if apart && self.have_clause(rel, other) && self.legal(st, rel, other)?.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether the two sets can be joined next; then the outer join or semijoin that this is, and whether `b` is its left
    /// side (PG `join_is_legal`).
    fn legal(&mut self, st: &mut PlannerState, a: usize, b: usize) -> Result<Option<Option<(usize, bool)>>> {
        let (x, y) = (self.rels[a].relids, self.rels[b].relids);
        let both = x.or(y);
        let mut found: Option<(usize, bool, bool)> = None;
        let mut must_be_left = false;
        for i in 0..self.p.specials.len() {
            let s = &self.p.specials[i];
            let (left, right) = (s.min_left, s.min_right);
            if !right.meets(both) || both.within(right) || (left.within(x) && right.within(x)) || (left.within(y) && right.within(y)) {
                continue;
            }
            let semi = s.kind == Kind::Semi;
            if semi && ((s.right.within(x) && s.right != x) || (s.right.within(y) && s.right != y)) {
                continue;
            }
            let (s_kind, s_right, read_left) = (s.kind, s.right, s.read_left);
            let matched = if left.within(x) && right.within(y) {
                Some((i, false, false))
            } else if left.within(y) && right.within(x) {
                Some((i, true, false))
            } else if semi && s_right == y && self.unique_path(st, b, i)?.is_some() {
                Some((i, false, true))
            } else if semi && s_right == x && self.unique_path(st, a, i)?.is_some() {
                Some((i, true, true))
            } else {
                None
            };
            if let Some((_, swapped, _)) = matched {
                // The condition reads its left side, which may not have done a semijoin that leaves out what it reads.
                if read_left.meets(self.p.not_passed_on(if swapped { y } else { x })) {
                    return Ok(None);
                }
                if found.is_some() {
                    return Ok(None);
                }
                found = matched;
            } else {
                if x.meets(right) && y.meets(right) {
                    continue;
                }
                if s_kind != Kind::Left || both.meets(left) {
                    return Ok(None);
                }
                must_be_left = true;
            }
        }
        let kind = found.map(|f| &self.p.specials[f.0]);
        if must_be_left && !kind.is_some_and(|s| s.kind == Kind::Left && s.strict) {
            return Ok(None);
        }
        let (rx, ry) = (&self.rels[a], &self.rels[b]);
        let (forward, backward) = (x.meets(ry.reads), y.meets(rx.reads));
        if forward && backward {
            return Ok(None);
        }
        let full = kind.is_some_and(|s| s.kind == Kind::Full);
        if forward && (found.is_some_and(|f| f.1 || f.2) || full || !x.meets(ry.reads_directly)) {
            return Ok(None);
        }
        if backward && (found.is_some_and(|f| !f.1 || f.2) || full || !y.meets(rx.reads_directly)) {
            return Ok(None);
        }
        let reads = rx.reads.or(ry.reads).minus(both);
        if !reads.is_empty() {
            let mut all = both;
            loop {
                let more = self.p.specials.iter().filter(|s| s.kind != Kind::Full && s.min_left.meets(all)).fold(all, |all, s| all.or(s.min_right));
                // What reads one of these from outside cannot give the join a value, and is joined as a whole.
                let more = self.initial.iter().map(|r| &self.rels[*r]).filter(|r| r.reads.meets(more)).fold(more, |all, r| all.or(r.relids));
                if more == all {
                    break;
                }
                all = more;
            }
            if all.meets(reads) {
                return Ok(None);
            }
        }
        Ok(Some(found.map(|f| (f.0, f.1))))
    }

    /// The outer joins that are done when `inputs` are joined by `special` (PG `add_outer_joins_to_relids`).
    fn with_outer_joins(&self, inputs: Relids, special: Option<&Special>) -> Relids {
        let Some(s) = special.filter(|s| s.id != 0) else { return inputs };
        if s.kind != Kind::Left {
            return inputs.with(s.id);
        }
        if !s.below_left.within(inputs) {
            return inputs;
        }
        let mut out = inputs.with(s.id);
        let mut above = s.above_left;
        if !above.is_empty() {
            for o in self.p.specials.iter().filter(|o| o.id != s.id && o.id != 0 && o.kind == Kind::Left) {
                let ready = o.min_left.within(out) && o.min_right.within(out) && o.below_left.within(out);
                if above.has(o.id) && !out.has(o.id) && ready {
                    out = out.with(o.id);
                    above = above.or(o.above_left);
                }
            }
        }
        out
    }

    // -----------------------------------------------------------------------------------------
    // One join
    // -----------------------------------------------------------------------------------------

    /// PG `make_join_rel`.
    fn join(&mut self, st: &mut PlannerState, a: usize, b: usize, found: &mut Vec<usize>) -> Result<()> {
        let Some(matched) = self.legal(st, a, b)? else { return Ok(()) };
        let inputs = self.rels[a].relids.or(self.rels[b].relids);
        let special = matched.map(|(i, _)| self.p.specials[i].clone());
        let (a, b) = if matched.is_some_and(|m| m.1) { (b, a) } else { (a, b) };
        let relids = self.with_outer_joins(inputs, special.as_ref());
        let at = matched.map(|m| m.0);
        let special = special.unwrap_or_else(|| {
            let (left, right) = (self.rels[a].relids, self.rels[b].relids);
            Special {
                kind: Kind::Inner,
                id: 0,
                min_left: left,
                read_left: left,
                min_right: right,
                left,
                right,
                above_left: Relids::EMPTY,
                above_right: Relids::EMPTY,
                below_left: Relids::EMPTY,
                below_right: Relids::EMPTY,
                strict: false,
                unique: None,
            }
        });
        let clauses = self.clauses_of(st, relids, a, b, &special);
        let rel = match self.at.get(&relids) {
            Some(rel) => *rel,
            None => {
                let rel = self.build(st, relids, a, b, &special, &clauses)?;
                found.push(rel);
                rel
            }
        };
        if self.rels[rel].is_empty() {
            return Ok(());
        }
        self.populate(st, rel, a, b, &special, at, &clauses)
    }

    fn build(&mut self, st: &PlannerState, relids: Relids, a: usize, b: usize, special: &Special, clauses: &[usize]) -> Result<usize> {
        let (x, y) = (&self.rels[a], &self.rels[b]);
        let rows = self.p.join_rows(st, special, relids, clauses, (x.rows, y.rows))?;
        let mut rel = Rel::new(relids, rows, self.p.width(st, relids));
        rel.computes = self.p.computed_cost(st, relids, &[self.rels[a].relids, self.rels[b].relids]);
        rel.first_rows = self.first_rows;
        rel.reads = x.reads.or(y.reads).minus(relids);
        rel.reads_directly = x.reads_directly.or(y.reads_directly).minus(relids);
        for c in x.joins.iter().chain(&y.joins) {
            if !self.p.clauses[*c].required.within(relids) && !rel.joins.contains(c) {
                rel.joins.push(*c);
            }
        }
        // Else no order would be found in which the rows that a value computed here reads come first.
        for c in self.p.computed.iter().filter(|c| c.at.within(relids) && !c.at.within(self.rels[a].relids) && !c.at.within(self.rels[b].relids)) {
            rel.reads_directly = rel.reads_directly.or(c.reads.minus(relids));
        }
        rel.class_joins = self.p.classes_leave(relids);
        self.rels.push(rel);
        self.at.insert(relids, self.rels.len() - 1);
        Ok(self.rels.len() - 1)
    }

    /// The conditions to check at this join (PG `build_joinrel_restrictlist`).
    fn clauses_of(&mut self, st: &PlannerState, relids: Relids, a: usize, b: usize, special: &Special) -> Vec<usize> {
        let (x, y) = (self.rels[a].relids, self.rels[b].relids);
        let both = x.or(y);
        let mut out: Vec<usize> = Vec::new();
        for id in self.rels[a].joins.iter().chain(&self.rels[b].joins) {
            let c = &self.p.clauses[*id];
            if !c.required.within(relids) || out.contains(id) {
                continue;
            }
            if (c.has_clone || c.is_clone) && (!c.required.within(both) || c.incompatible.meets(both)) {
                continue;
            }
            out.push(*id);
        }
        out.extend(self.p.join_equalities(st, relids, x, y, special.id != 0));
        out
    }

    fn mark_empty(&mut self, rel: usize) {
        let r = &mut self.rels[rel];
        r.rows = 0.0;
        r.paths = vec![Rc::new(Path {
            what: What::Nothing,
            relids: r.relids,
            rows: 0.0,
            cost: Cost::default(),
            again: Cost::default(),
            disabled: 0,
            width: r.width,
            keys: Vec::new(),
            needs: r.reads,
            checks: Vec::new(),
            searches: false,
            keeps_rows: true,
            goes_back: false,
        })];
        r.settle();
    }

    /// PG `populate_joinrel_with_paths`.
    fn populate(&mut self, st: &mut PlannerState, rel: usize, a: usize, b: usize, special: &Special, at: Option<usize>, clauses: &[usize]) -> Result<()> {
        let relids = self.rels[rel].relids;
        let never = |p: &Problem, above: bool| clauses.iter().any(|c| (!above || p.clauses[*c].filters_in(relids)) && is_false(&p.clauses[*c].expr));
        let (left_empty, right_empty) = (self.rels[a].is_empty(), self.rels[b].is_empty());
        let nothing = match special.kind {
            Kind::Inner | Kind::Semi => left_empty || right_empty || never(&self.p, false),
            Kind::Left | Kind::Anti => left_empty || never(&self.p, true),
            Kind::Full => (left_empty && right_empty) || never(&self.p, true),
        };
        let mut offer = |s: &mut Search, st: &mut PlannerState, outer, inner, how| s.add_paths(st, rel, outer, inner, how, special, at, clauses);
        if special.kind == Kind::Semi {
            if special.min_left.within(self.rels[a].relids) && special.min_right.within(self.rels[b].relids) {
                if nothing {
                    self.mark_empty(rel);
                    return Ok(());
                }
                offer(self, st, a, b, Match::Semi)?;
            }
            let unique = match at {
                Some(i) if special.right == self.rels[b].relids => self.unique_path(st, b, i)?.is_some(),
                _ => false,
            };
            if unique {
                if nothing {
                    self.mark_empty(rel);
                    return Ok(());
                }
                offer(self, st, a, b, Match::UniqueInner)?;
                offer(self, st, b, a, Match::UniqueOuter)?;
            }
            return Ok(());
        }
        if nothing {
            self.mark_empty(rel);
            return Ok(());
        }
        let left_like = matches!(special.kind, Kind::Left | Kind::Anti);
        if left_like && !right_empty && never(&self.p, false) && self.rels[b].relids.within(special.right) {
            self.mark_empty(b);
        }
        match special.kind {
            Kind::Inner => {
                offer(self, st, a, b, Match::Inner)?;
                offer(self, st, b, a, Match::Inner)
            }
            Kind::Left => {
                offer(self, st, a, b, Match::Left)?;
                offer(self, st, b, a, Match::Right)
            }
            Kind::Anti => offer(self, st, a, b, Match::Anti),
            Kind::Semi => Ok(()),
            Kind::Full => {
                offer(self, st, a, b, Match::Full)?;
                offer(self, st, b, a, Match::Full)?;
                if self.rels[rel].paths.is_empty() {
                    return Err(crate::join::full_join_error());
                }
                Ok(())
            }
        }
    }

    /// Whether the conditions leave at most one row of `inner` for each row of `outer` (PG `innerrel_is_unique`).
    fn is_unique(&mut self, st: &PlannerState, relids: Relids, outer: usize, inner: usize, outer_join: bool, clauses: &[usize]) -> Result<bool> {
        let (x, y) = (self.rels[outer].relids, self.rels[inner].relids);
        let Some(entry) = y.single().and_then(|id| self.p.entry(id)) else { return Ok(false) };
        if let Some(known) = self.unique_by.get(&(y, x)) {
            return Ok(*known);
        }
        let mut keys = Vec::new();
        for c in clauses.iter().map(|c| &self.p.clauses[*c]) {
            if (outer_join && c.filters_in(relids)) || !c.joins || c.families.is_empty() {
                continue;
            }
            let (Some(outer_is_left), Some((a, b))) = (c.sides(x, y), c.operands()) else { continue };
            keys.push((self.p.plain(&c.compared(if outer_is_left { b } else { a }))?, c.families.to_vec()));
        }
        let unique = !keys.is_empty() && crate::join::is_unique_by(st, &entry.plan, &keys);
        self.unique_by.insert((y, x), unique);
        Ok(unique)
    }

    /// A semijoin whose right side is one relation with at most one row for each row of the left side is an inner
    /// join (PG `reduce_unique_semijoins`).
    pub fn reduce_unique_semijoins(&mut self, st: &PlannerState) -> Result<()> {
        // The rows of an UPDATE, DELETE or a locking clause are read again when another transaction changed them, and
        // that recheck only knows how to ask a semijoin for a partner.
        if self.p.entries.iter().flatten().any(|e| e.scan().is_some_and(|s| s.with_rowid)) {
            return Ok(());
        }
        let mut at = 0;
        while let Some(special) = self.p.specials.get(at) {
            let (kind, x, y) = (special.kind, special.min_left, special.min_right);
            let entry = y.single().filter(|_| kind == Kind::Semi);
            let Some((rel, id)) = entry.and_then(|id| Some((*self.at.get(&y)?, id))) else {
                at += 1;
                continue;
            };
            let both = x.or(y);
            let mut clauses: Vec<usize> = self.rels[rel].joins.clone();
            clauses.retain(|c| self.p.clauses[*c].required.within(both));
            clauses.extend(self.p.join_equalities(st, both, x, y, false));
            let mut keys = Vec::new();
            for c in clauses.iter().map(|c| &self.p.clauses[*c]) {
                if !c.joins || c.families.is_empty() {
                    continue;
                }
                let (Some(outer_is_left), Some((a, b))) = (c.sides(x, y), c.operands()) else { continue };
                keys.push((self.p.plain(&c.compared(if outer_is_left { b } else { a }))?, c.families.to_vec()));
            }
            match self.p.entry(id) {
                Some(entry) if !keys.is_empty() && crate::join::is_unique_by(st, &entry.plan, &keys) => {
                    self.p.specials.remove(at);
                }
                _ => at += 1,
            }
        }
        Ok(())
    }

    fn add_paths(
        &mut self,
        st: &mut PlannerState,
        rel: usize,
        outer: usize,
        inner: usize,
        how: Match,
        special: &Special,
        at: Option<usize>,
        clauses: &[usize],
    ) -> Result<()> {
        let relids = self.rels[rel].relids;
        let (x, y) = (self.rels[outer].relids, self.rels[inner].relids);
        let unique = match how {
            Match::Semi | Match::Anti => false,
            Match::UniqueInner => special.min_left.within(x),
            _ => self.is_unique(st, relids, outer, inner, how.is_outer(), clauses)?,
        };
        let options = &st.ctx.options;
        let (merge_on, hash_on) = (options.enable_mergejoin, options.enable_hashjoin);
        let (mut merge, mut merge_allowed) = (Vec::new(), true);
        if merge_on || how == Match::Full {
            (merge, merge_allowed) = self.merge_clauses(st, relids, (x, y), how, clauses);
        }
        let own: Vec<usize> = clauses.iter().copied().filter(|c| !how.is_outer() || !self.p.clauses[*c].filters_in(relids)).collect();
        let partners = if matches!(how, Match::Semi | Match::Anti) || unique {
            // For an inner join, the share of the pairs stands for that of the rows with a partner.
            let half = matches!(special.kind, Kind::Semi | Kind::Anti);
            let side = Partners { right: special.right, right_rows: self.rels[inner].rows };
            let found = self.p.share(st, &own, half.then_some(side))?;
            let all = self.p.share(st, &own, None)?;
            Some((found, if found > 0.0 { (all * self.rels[inner].rows / found).max(1.0) } else { 1.0 }))
        } else {
            None
        };
        let mut sources = self.rels[rel].reads;
        for s in &self.p.specials {
            if relids.meets(s.min_right) && !relids.meets(s.min_left) {
                sources = sources.or(self.p.base.minus(s.min_right));
            }
            if s.kind == Kind::Full && relids.meets(s.min_left) && !relids.meets(s.min_right) {
                sources = sources.or(self.p.base.minus(s.min_left));
            }
        }
        let extra = Extra { special, clauses, merge, unique, partners, sources };
        if merge_allowed {
            self.sort_both(st, rel, outer, inner, how, at, &extra)?;
            self.match_outer(st, rel, outer, inner, how, at, &extra)?;
        }
        if hash_on || how == Match::Full {
            self.hash_both(st, rel, outer, inner, how, at, &extra)?;
        }
        Ok(())
    }

    /// PG `select_mergejoin_clauses`.
    fn merge_clauses(&mut self, st: &PlannerState, relids: Relids, (x, y): (Relids, Relids), how: Match, clauses: &[usize]) -> (Vec<usize>, bool) {
        let mut out = Vec::new();
        // An equality of two types is no key here, and still lets a RIGHT or FULL join run (`join::two_types`).
        let (mut others, mut hashed) = (false, false);
        for id in clauses {
            let c = &self.p.clauses[*id];
            if how.is_outer() && c.filters_in(relids) {
                continue;
            }
            if !c.joins || c.families.is_empty() || !super::make::can_compare(st, c) {
                match c.sides(x, y).and_then(|_| crate::join::equality_of_two_types(&c.expr)) {
                    Some(op) => (others, hashed) = (others || !op.can_merge, hashed || op.can_hash),
                    None => others |= !matches!(c.expr.kind, ExprKind::Const(_)),
                }
                continue;
            }
            let fixed = |class: Option<usize>| class.is_none_or(|id| self.p.classes.get(id).has_const);
            if c.sides(x, y).is_none() || fixed(c.left_class) || fixed(c.right_class) {
                others = true;
                continue;
            }
            out.push(*id);
        }
        // A clause that only hashes leaves no hash keys here: a merge join without them stands in for PG's hash join.
        let stands_in = hashed && !out.iter().any(|c| self.p.clauses[*c].hashes);
        (out, !others || stands_in || !matches!(how, Match::Right | Match::Full))
    }

    /// The classes of the operands of `clause` for these sides, the outer one first.
    fn classes_of(&self, clause: usize, outer: Relids, inner: Relids) -> (usize, usize) {
        let c = &self.p.clauses[clause];
        let of = |class: Option<usize>| class.map_or(usize::MAX, |id| self.p.classes.known(id));
        let (left, right) = (of(c.left_class), of(c.right_class));
        if c.sides(outer, inner) == Some(false) { (right, left) } else { (left, right) }
    }

    /// PG `find_mergeclauses_for_outer_pathkeys`.
    fn merge_clauses_for(&self, keys: &[Key], clauses: &[usize], x: Relids, y: Relids) -> Vec<usize> {
        let mut out = Vec::new();
        for key in keys {
            let before = out.len();
            out.extend(clauses.iter().copied().filter(|c| self.classes_of(*c, x, y).0 == key.class));
            if out.len() == before {
                break;
            }
        }
        out
    }

    /// PG `make_inner_pathkeys_for_merge`.
    fn inner_keys(&self, clauses: &[usize], outer: &[Key], x: Relids, y: Relids) -> Vec<Key> {
        let mut out: Vec<Key> = Vec::new();
        for c in clauses {
            let (o, i) = self.classes_of(*c, x, y);
            let Some(key) = outer.iter().find(|k| k.class == o) else { break };
            let key = Key { class: i, ..*key };
            if !self.p.is_redundant(&key, &out) {
                out.push(key);
            }
        }
        out
    }

    /// PG `select_outer_pathkeys_for_merge`.
    fn outer_keys(&self, clauses: &[usize], relids: Relids, x: Relids, y: Relids) -> Vec<Key> {
        let mut classes: Vec<(usize, i64)> = Vec::new();
        for c in clauses {
            let class = self.classes_of(*c, x, y).0;
            if !classes.iter().any(|(known, _)| *known == class) {
                let others = self.p.classes.get(class).members.iter().filter(|m| !m.constant && !m.relids.meets(relids)).count();
                classes.push((class, others as i64));
            }
        }
        let mut out = Vec::new();
        if !self.keys.is_empty() {
            let matches = self.keys.iter().take_while(|k| classes.iter().any(|(c, _)| *c == k.class)).count();
            if matches == self.keys.len() {
                out = self.keys.clone();
                for (class, score) in &mut classes {
                    if out.iter().any(|k| k.class == *class) {
                        *score = -1;
                    }
                }
            } else if matches == clauses.len() {
                return self.keys[..matches].to_vec();
            }
        }
        loop {
            let mut best: Option<usize> = None;
            for (i, (_, score)) in classes.iter().enumerate() {
                if *score >= 0 && best.is_none_or(|b| *score > classes[b].1) {
                    best = Some(i);
                }
            }
            let Some(best) = best else { return out };
            classes[best].1 = -1;
            let class = classes[best].0;
            let family = self.p.classes.get(class).families.first().copied().unwrap_or_default();
            out.push(Key { class, family, descending: false, nulls_first: false });
        }
    }

    /// The part of an order that something above `rel` may use (PG `truncate_useless_pathkeys`).
    pub fn useful(&self, rel: &Rel, keys: &[Key]) -> Vec<Key> {
        let right_way = |k: &Key| match self.keys.iter().find(|q| q.class == k.class && q.family == k.family) {
            Some(q) => q.descending == k.descending,
            None => !k.descending,
        };
        let merges = |k: &Key| {
            let of_class = rel.class_joins && self.p.useful_for_merging(k.class, rel.relids);
            of_class || rel.joins.iter().map(|c| &self.p.clauses[*c]).any(|c| {
                let is = |class: Option<usize>| class.is_some_and(|id| self.p.classes.known(id) == k.class);
                !c.families.is_empty() && (is(c.left_class) || is(c.right_class))
            })
        };
        let for_merge = keys.iter().take_while(|k| right_way(k) && merges(k)).count();
        let for_order = keys.iter().zip(&self.keys).take_while(|(a, b)| a == b).count();
        let for_groups = if self.any_order { keys.iter().take_while(|k| self.keys.iter().any(|q| q.class == k.class)).count() } else { 0 };
        keys[..for_merge.max(for_order).max(for_groups)].to_vec()
    }

    fn joined_keys(&self, rel: usize, how: Match, keys: &[Key]) -> Vec<Key> {
        if matches!(how, Match::Full | Match::Right) { Vec::new() } else { self.useful(&self.rels[rel], keys) }
    }

    /// PG `sort_inner_and_outer`.
    fn sort_both(&mut self, st: &mut PlannerState, rel: usize, outer: usize, inner: usize, how: Match, at: Option<usize>, extra: &Extra) -> Result<()> {
        if extra.merge.is_empty() {
            return Ok(());
        }
        let (x, y) = (self.rels[outer].relids, self.rels[inner].relids);
        let (Some(o), Some(i)) = (self.rels[outer].cheapest.clone(), self.rels[inner].cheapest.clone()) else { return Ok(()) };
        if o.needs.meets(y) || i.needs.meets(x) {
            return Ok(());
        }
        let (Some(o), Some(i)) = self.made_unique(st, (outer, o), (inner, i), how, at)? else { return Ok(()) };
        let all = self.outer_keys(&extra.merge, self.rels[rel].relids, x, y);
        for front in 0..all.len() {
            let mut keys = all.clone();
            let first = keys.remove(front);
            keys.insert(0, first);
            let clauses = self.merge_clauses_for(&keys, &extra.merge, x, y);
            let inner_keys = self.inner_keys(&clauses, &keys, x, y);
            let gives = self.joined_keys(rel, how, &keys);
            self.try_merge(st, rel, (&o, Some(keys)), (&i, Some(inner_keys)), gives, clauses, how, extra)?;
        }
        Ok(())
    }

    /// The inputs, with the side `how` asks for made unique.
    #[allow(clippy::type_complexity)]
    fn made_unique(
        &mut self,
        st: &PlannerState,
        (outer, o): (usize, Rc<Path>),
        (inner, i): (usize, Rc<Path>),
        how: Match,
        at: Option<usize>,
    ) -> Result<(Option<Rc<Path>>, Option<Rc<Path>>)> {
        Ok(match (how, at) {
            (Match::UniqueOuter, Some(at)) => (self.unique_path(st, outer, at)?, Some(i)),
            (Match::UniqueInner, Some(at)) => (Some(o), self.unique_path(st, inner, at)?),
            _ => (Some(o), Some(i)),
        })
    }

    /// PG `match_unsorted_outer`.
    fn match_outer(&mut self, st: &mut PlannerState, rel: usize, outer: usize, inner: usize, how: Match, at: Option<usize>, extra: &Extra) -> Result<()> {
        let nests = !matches!(how, Match::Right | Match::Full);
        let all_clauses = !nests;
        let (x, y) = (self.rels[outer].relids, self.rels[inner].relids);
        let mut cheapest = self.rels[inner].cheapest.clone().filter(|p| !p.needs.meets(x));
        let mut kept = None;
        if how == Match::UniqueInner {
            if cheapest.is_none() {
                return Ok(());
            }
            cheapest = match at {
                Some(at) => self.unique_path(st, inner, at)?,
                None => None,
            };
        } else if nests && st.ctx.options.enable_material {
            kept = cheapest.as_ref().filter(|p| !p.keeps_rows).map(|p| Rc::new(self.kept(st, p)));
        }
        for mut o in self.rels[outer].paths.clone() {
            if o.needs.meets(y) {
                continue;
            }
            if how == Match::UniqueOuter {
                if !self.rels[outer].cheapest.as_ref().is_some_and(|c| Rc::ptr_eq(c, &o)) {
                    continue;
                }
                let Some(at) = at else { continue };
                let Some(unique) = self.unique_path(st, outer, at)? else { continue };
                o = unique;
            }
            let gives = self.joined_keys(rel, how, &o.keys);
            if how == Match::UniqueInner {
                if let Some(i) = &cheapest {
                    self.try_nest(st, rel, &o, i, &gives, how, extra)?;
                }
            } else if nests {
                for i in self.rels[inner].by_needs.clone() {
                    self.try_nest(st, rel, &o, &i, &gives, how, extra)?;
                    if let Some(i) = self.remembered(st, (outer, &o), (inner, &i), how, extra)? {
                        self.try_nest(st, rel, &o, &Rc::new(i), &gives, how, extra)?;
                    }
                }
                if let Some(i) = &kept {
                    self.try_nest(st, rel, &o, i, &gives, how, extra)?;
                }
            }
            if how == Match::UniqueOuter {
                continue;
            }
            if let Some(i) = &cheapest {
                self.merge_with(st, rel, inner, &o, i, &gives, how, extra, all_clauses)?;
            }
        }
        Ok(())
    }

    /// PG `generate_mergejoin_paths`.
    fn merge_with(
        &mut self,
        st: &mut PlannerState,
        rel: usize,
        inner: usize,
        o: &Rc<Path>,
        cheapest: &Rc<Path>,
        gives: &[Key],
        how: Match,
        extra: &Extra,
        all_clauses: bool,
    ) -> Result<()> {
        let (x, y) = (o.relids, self.rels[inner].relids);
        let clauses = self.merge_clauses_for(&o.keys, &extra.merge, x, y);
        if (clauses.is_empty() && how != Match::Full) || (all_clauses && clauses.len() != extra.merge.len()) {
            return Ok(());
        }
        let keys = self.inner_keys(&clauses, &o.keys, x, y);
        self.try_merge(st, rel, (o, None), (cheapest, Some(keys.clone())), gives.to_vec(), clauses.clone(), how, extra)?;
        if how == Match::UniqueInner {
            return Ok(());
        }
        let sorted = cheapest.keys.starts_with(&keys);
        let (mut best_total, mut best_startup) = (sorted.then(|| cheapest.clone()), sorted.then(|| cheapest.clone()));
        for count in (1..=keys.len()).rev() {
            let wanted = &keys[..count];
            let fewer = |s: &Search| if count < keys.len() { s.clauses_for_inner(&clauses, wanted, x, y) } else { clauses.clone() };
            if let Some(i) = self.rels[inner].sorted_by(wanted, false) {
                if best_total.as_ref().is_none_or(|b| compare_costs(&i, b, false).is_lt()) {
                    let clauses = fewer(self);
                    self.try_merge(st, rel, (o, None), (&i, None), gives.to_vec(), clauses, how, extra)?;
                    best_total = Some(i);
                }
            }
            if let Some(i) = self.rels[inner].sorted_by(wanted, true) {
                if best_startup.as_ref().is_none_or(|b| compare_costs(&i, b, true).is_lt()) {
                    if !best_total.as_ref().is_some_and(|b| Rc::ptr_eq(b, &i)) {
                        let clauses = fewer(self);
                        self.try_merge(st, rel, (o, None), (&i, None), gives.to_vec(), clauses, how, extra)?;
                    }
                    best_startup = Some(i);
                }
            }
            if all_clauses {
                break;
            }
        }
        Ok(())
    }

    /// PG `trim_mergeclauses_for_inner_pathkeys`.
    fn clauses_for_inner(&self, clauses: &[usize], keys: &[Key], x: Relids, y: Relids) -> Vec<usize> {
        let mut out = Vec::new();
        let (mut at, mut matched) = (0, false);
        for c in clauses {
            let class = self.classes_of(*c, x, y).1;
            if keys.get(at).is_none_or(|k| k.class != class) {
                if !matched {
                    break;
                }
                (at, matched) = (at + 1, false);
                if keys.get(at).is_none_or(|k| k.class != class) {
                    break;
                }
            }
            out.push(*c);
            matched = true;
        }
        out
    }

    /// PG `hash_inner_and_outer`.
    fn hash_both(&mut self, st: &mut PlannerState, rel: usize, outer: usize, inner: usize, how: Match, at: Option<usize>, extra: &Extra) -> Result<()> {
        let relids = self.rels[rel].relids;
        let (x, y) = (self.rels[outer].relids, self.rels[inner].relids);
        let usable = |c: &usize| {
            let c = &self.p.clauses[*c];
            !(how.is_outer() && c.filters_in(relids)) && c.hashes && c.sides(x, y).is_some() && super::make::can_compare(st, c)
        };
        let clauses: Vec<usize> = extra.clauses.iter().copied().filter(usable).collect();
        if clauses.is_empty() {
            return Ok(());
        }
        let quickest = self.rels[outer].quickest.clone();
        let (Some(o), Some(i)) = (self.rels[outer].cheapest.clone(), self.rels[inner].cheapest.clone()) else { return Ok(()) };
        if o.needs.meets(y) || i.needs.meets(x) {
            return Ok(());
        }
        if matches!(how, Match::UniqueOuter | Match::UniqueInner) {
            let cheapest = o.clone();
            let (Some(o), Some(i)) = self.made_unique(st, (outer, o), (inner, i), how, at)? else { return Ok(()) };
            self.try_hash(st, rel, &o, &i, &clauses, how, extra)?;
            if let Some(q) = quickest.filter(|q| how == Match::UniqueInner && !Rc::ptr_eq(q, &cheapest)) {
                self.try_hash(st, rel, &q, &i, &clauses, how, extra)?;
            }
            return Ok(());
        }
        if let Some(q) = &quickest {
            self.try_hash(st, rel, q, &i, &clauses, how, extra)?;
        }
        for op in self.rels[outer].by_needs.clone() {
            if op.needs.meets(y) {
                continue;
            }
            for ip in self.rels[inner].by_needs.clone() {
                let done = quickest.as_ref().is_some_and(|q| Rc::ptr_eq(q, &op)) && Rc::ptr_eq(&ip, &i);
                if !ip.needs.meets(x) && !done {
                    self.try_hash(st, rel, &op, &ip, &clauses, how, extra)?;
                }
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Paths
    // -----------------------------------------------------------------------------------------

    fn operators(&self, st: &PlannerState, clauses: &[usize]) -> f64 {
        clauses.iter().map(|c| crate::qual_order::per_row(st.ctx.env, &st.subplans, &self.p.clauses[*c].expr)).sum()
    }

    /// Whether `clause` can be checked by a path of `rel` when the members of `known` are there (PG
    /// `join_clause_is_movable_into`).
    pub fn movable_into(&self, clause: usize, rel: Relids, known: Relids) -> bool {
        let c = &self.p.clauses[clause];
        c.relids.within(known) && c.relids.meets(rel) && !c.outer.meets(rel)
    }

    /// Conditions with outer rows that a join path has to check, in front of its own (PG `get_joinrel_parampathinfo`), and
    /// its rows.
    fn with_needs(&mut self, st: &PlannerState, rel: usize, o: &Path, i: &Path, needs: Relids, clauses: Vec<usize>, special: &Special) -> Result<(Vec<usize>, f64)> {
        if needs.is_empty() {
            return Ok((clauses, self.rels[rel].rows));
        }
        let relids = self.rels[rel].relids;
        let known = relids.or(needs);
        let of = |p: &Path| if p.needs.is_empty() { Relids::EMPTY } else { p.relids.or(p.needs) };
        let (by_outer, by_inner) = (of(o), of(i));
        let mut out: Vec<usize> = Vec::new();
        for c in &self.rels[rel].joins {
            let checked = self.movable_into(*c, o.relids, by_outer) || self.movable_into(*c, i.relids, by_inner);
            if self.movable_into(*c, relids, known) && !checked {
                out.push(*c);
            }
        }
        let mut dropped = Vec::new();
        for c in self.p.join_equalities(st, known, needs, relids, false) {
            if self.movable_into(c, o.relids, by_outer) {
                continue;
            }
            if self.movable_into(c, i.relids, by_inner) {
                dropped.extend(self.p.clauses[c].left_class);
                continue;
            }
            out.push(c);
        }
        let mut again = Vec::new();
        for class in dropped {
            self.p.class_equalities(st, class, o.relids.or(needs), needs, o.relids, &mut again);
        }
        out.extend(again.into_iter().filter(|c| !self.movable_into(*c, o.relids, by_outer)));
        out.extend(clauses);
        let rows = match self.rows_by_needs.get(&(relids, needs)) {
            Some(rows) => *rows,
            None => {
                let rows = self.p.join_rows(st, special, relids, &out, (o.rows, i.rows))?.min(self.rels[rel].rows);
                self.rows_by_needs.insert((relids, needs), rows);
                rows
            }
        };
        Ok((out, rows))
    }

    fn try_nest(&mut self, st: &mut PlannerState, rel: usize, o: &Rc<Path>, i: &Rc<Path>, gives: &[Key], how: Match, extra: &Extra) -> Result<()> {
        let id = extra.special.id;
        if id != 0 && (o.needs.has(id) || i.needs.has(id)) {
            return Ok(());
        }
        let needs = if i.needs.is_empty() { o.needs } else { o.needs.or(i.needs).minus(o.relids) };
        let star = i.needs.meets(o.relids) && !i.needs.minus(o.relids).is_empty();
        if !needs.is_empty() && !needs.meets(extra.sources) && !star {
            return Ok(());
        }
        // The outer rows have nothing of the right side of a semijoin done in them to look up by.
        if i.needs.meets(self.p.not_passed_on(o.relids)) {
            return Ok(());
        }
        let mut clauses = extra.clauses.to_vec();
        if i.needs.meets(o.relids) {
            let known = i.relids.or(i.needs);
            let checked = |c: usize| {
                let serial = self.p.clauses[c].serial;
                // An input does not check a condition with a sub-select (`Search::checks`): it stays on the join.
                (self.movable_into(c, i.relids, known) && !self.p.has_plan(c)) || i.checks.iter().any(|k| self.p.clauses[*k].serial == serial)
            };
            clauses.retain(|c| !checked(*c));
        }
        let (clauses, rows) = self.with_needs(st, rel, o, i, needs, clauses, extra.special)?;
        let first_only = extra.partners;
        let pairs = Pairs { join: join_type(how), on_keys: 0.0, first_only };
        let searched = clauses.is_empty() && i.searches;
        let cost = nested(o.input(), i.input(), pairs, self.operators(st, &clauses), searched);
        let off = u32::from(!st.ctx.options.enable_nestloop);
        let join = Joined { how, outer: o.clone(), inner: i.clone(), relids: self.rels[rel].relids, clauses, done: Vec::new(), unique: extra.unique };
        self.offer(rel, What::Nested(join), rows, cost, o.disabled + i.disabled + off, gives.to_vec(), needs);
        Ok(())
    }

    fn offer(&mut self, rel: usize, what: What, rows: f64, cost: Cost, disabled: u32, keys: Vec<Key>, needs: Relids) {
        let r = &mut self.rels[rel];
        let again = match &what {
            What::Hashed { .. } => Cost { startup: 0.0, total: cost.total - cost.startup },
            _ => cost,
        };
        let (relids, width) = (r.relids, r.width);
        r.add(Path { what, relids, rows, cost, again, disabled, width, keys, needs, checks: Vec::new(), searches: false, keeps_rows: false, goes_back: false });
    }

    /// Whether a path other than a nested loop may depend on these outer rows.
    fn may_need(&self, o: &Path, i: &Path, extra: &Extra) -> Option<Relids> {
        let id = extra.special.id;
        if id != 0 && (o.needs.has(id) || i.needs.has(id)) {
            return None;
        }
        let needs = o.needs.or(i.needs);
        (needs.is_empty() || needs.meets(extra.sources)).then_some(needs)
    }

    /// The pairs of rows that `keys` leave.
    fn pairs(&self, st: &PlannerState, keys: &[usize], rows: (f64, f64)) -> Result<f64> {
        // The share first, as PostgreSQL multiplies: it decides how a half is rounded.
        Ok(clamp_rows(self.p.share(st, keys, None)? * rows.0 * rows.1))
    }

    fn try_merge(
        &mut self,
        st: &mut PlannerState,
        rel: usize,
        (o, sort_outer): (&Rc<Path>, Option<Vec<Key>>),
        (i, sort_inner): (&Rc<Path>, Option<Vec<Key>>),
        gives: Vec<Key>,
        keys: Vec<usize>,
        how: Match,
        extra: &Extra,
    ) -> Result<()> {
        let Some(needs) = self.may_need(o, i, extra) else { return Ok(()) };
        let sort_outer = sort_outer.filter(|k| !k.is_empty() && !o.keys.starts_with(k));
        let sort_inner = sort_inner.filter(|k| !k.is_empty() && !i.keys.starts_with(k));
        let (clauses, rows) = self.with_needs(st, rel, o, i, needs, extra.clauses.to_vec(), extra.special)?;
        let rest: Vec<usize> = clauses.iter().copied().filter(|c| !keys.contains(c)).collect();
        let (memory, may_keep, sort_off, merge_off) = {
            let o = &st.ctx.options;
            (o.work_mem, o.enable_material, u32::from(!o.enable_sort), u32::from(!o.enable_mergejoin))
        };
        let join = join_type(how);
        let spans = match keys.first() {
            Some(first) => {
                let c = &self.p.clauses[*first];
                let Some((a, b)) = c.operands() else { return Ok(()) };
                let reversed = c.sides(o.relids, i.relids) == Some(false);
                let (a, b) = if reversed { (b, a) } else { (a, b) };
                let key = (*first, reversed, join as u8);
                match self.spans.get(&key) {
                    Some(known) => *known,
                    None => {
                        let (left, right) = (self.p.values(st, a, o.rows)?, self.p.values(st, b, i.rows)?);
                        let spans = join_size::spans_of(join, (&left, &right), (a.ty, b.ty))?;
                        self.spans.insert(key, spans);
                        spans
                    }
                }
            }
            None => [Span { start: 0.0, end: 1.0 }; 2],
        };
        let sorted = |p: &Path, sort: &Option<Vec<Key>>| if sort.is_some() { p.input().sorted(memory) } else { p.input() };
        let (left, right) = (sorted(o, &sort_outer), sorted(i, &sort_inner));
        let pairs = Pairs { join, on_keys: self.pairs(st, &keys, (o.rows, i.rows))?, first_only: extra.partners };
        let once = extra.partners.is_some() && clauses.len() == keys.len();
        let rows_of = InnerRows { sorted: sort_inner.is_some(), goes_back: sort_inner.is_some() || i.goes_back, once, may_keep };
        let merge = merged(left, right, spans, pairs, keys.len(), self.operators(st, &rest), rows_of, memory);
        let sorts = u32::from(sort_outer.is_some()) + u32::from(sort_inner.is_some());
        let disabled = o.disabled + i.disabled + merge_off + sorts * sort_off;
        let by = sort_outer.clone().unwrap_or_else(|| o.keys.clone());
        let join = Joined { how, outer: o.clone(), inner: i.clone(), relids: self.rels[rel].relids, clauses: rest, done: Vec::new(), unique: extra.unique };
        let what = What::Merged { join, keys, by, sorts: [sort_outer, sort_inner], kept: merge.kept };
        self.offer(rel, what, rows, merge.cost, disabled, gives, needs);
        Ok(())
    }

    fn try_hash(&mut self, st: &mut PlannerState, rel: usize, o: &Rc<Path>, i: &Rc<Path>, keys: &[usize], how: Match, extra: &Extra) -> Result<()> {
        let Some(needs) = self.may_need(o, i, extra) else { return Ok(()) };
        let (clauses, rows) = self.with_needs(st, rel, o, i, needs, extra.clauses.to_vec(), extra.special)?;
        let rest: Vec<usize> = clauses.iter().copied().filter(|c| !keys.contains(c)).collect();
        let (memory, off) = (st.ctx.options.hash_mem, u32::from(!st.ctx.options.enable_hashjoin));
        let (buckets, batches) = hash_table(i.rows, i.width, memory);
        let hashed_keys: Vec<Option<&BoundExpr>> = keys
            .iter()
            .map(|c| &self.p.clauses[*c])
            .map(|c| c.operands().map(|(a, b)| if c.sides(o.relids, i.relids) == Some(false) { a } else { b }))
            .collect();
        let of_entry = |rt| self.p.entry(crate::joins::relids::NullSets::entry(rt)).and_then(|e| e.scan());
        let (mut bucket, joint) = join_size::joint_bucket(st, self.p.level, &hashed_keys, of_entry)?;
        for ((key, _), clause) in hashed_keys.iter().zip(joint).zip(keys).filter(|((_, joint), _)| !joint) {
            let Some(key) = *key else { continue };
            // Rows made unique come once each.
            let share = if matches!(i.what, What::Unique { .. }) {
                1.0 / (buckets * batches)
            } else {
                let reversed = self.p.clauses[*clause].sides(o.relids, i.relids) == Some(false);
                let of = (*clause, reversed, (buckets * batches).to_bits(), i.rows.to_bits());
                match self.buckets.get(&of) {
                    Some(known) => *known,
                    None => {
                        let found = join_size::share_of_bucket(&self.p.values(st, key, i.rows)?, buckets * batches);
                        self.buckets.insert(of, found);
                        found
                    }
                }
            };
            bucket = bucket.min(share);
        }
        let pairs = Pairs { join: join_type(how), on_keys: self.pairs(st, keys, (o.rows, i.rows))?, first_only: extra.partners };
        let cost = hashed(o.input(), i.input(), pairs, keys.len(), bucket, self.operators(st, &rest), memory);
        let join = Joined { how, outer: o.clone(), inner: i.clone(), relids: self.rels[rel].relids, clauses: rest, done: Vec::new(), unique: extra.unique };
        self.offer(rel, What::Hashed { join, keys: keys.to_vec() }, rows, cost, o.disabled + i.disabled + off, Vec::new(), needs);
        Ok(())
    }

    /// `path` with its rows kept to be read again.
    fn kept(&self, st: &PlannerState, path: &Rc<Path>) -> Path {
        let Input { cost, again, .. } = path.input().kept(st.ctx.options.work_mem);
        Path {
            what: What::Kept(path.clone()),
            cost,
            again,
            keys: path.keys.clone(),
            checks: path.checks.clone(),
            searches: false,
            keeps_rows: true,
            goes_back: true,
            ..*path.as_ref()
        }
    }

    /// `i` with the rows it found for the last values of the outer row kept by these values (PG `get_memoize_path`).
    fn remembered(&mut self, st: &PlannerState, (outer, o): (usize, &Rc<Path>), (inner, i): (usize, &Rc<Path>), how: Match, extra: &Extra) -> Result<Option<Path>> {
        if !st.ctx.options.enable_memoize || self.rels[outer].rows < 2.0 {
            return Ok(None);
        }
        let y = self.rels[inner].relids;
        let mut reads: Vec<BoundExpr> = y.single().and_then(|id| self.p.entry(id)).map(|e| e.reads.clone()).unwrap_or_default();
        reads.extend(self.p.computed_reads(y));
        if (i.checks.is_empty() && reads.is_empty()) || (!extra.unique && matches!(how, Match::Semi | Match::Anti)) {
            return Ok(None);
        }
        let known = |c: &usize| i.checks.iter().any(|k| self.p.clauses[*k].serial == self.p.clauses[*c].serial);
        if extra.unique && (i.needs.is_empty() || !extra.clauses.iter().all(known)) {
            return Ok(None);
        }
        let own = y.single().and_then(|id| self.p.entry(id)).map(|e| e.quals.as_slice()).unwrap_or_default();
        if own.iter().chain(&i.checks).any(|c| is_volatile(&self.p.clauses[*c].expr)) || self.p.returns_volatile(y) {
            return Ok(None);
        }
        let x = self.rels[outer].relids;
        let (mut by, mut binary): (Vec<BoundExpr>, bool) = (Vec::new(), false);
        for c in i.checks.iter().map(|c| &self.p.clauses[*c]) {
            let (Some(outer_is_left), Some((a, b))) = (c.sides(x, y), c.operands()) else { return Ok(None) };
            let mut key = (if outer_is_left { a } else { b }).clone();
            if !super::make::can_hash(st, &key) {
                return Ok(None);
            }
            // Cached values are told apart as the condition tells them apart (PG `paraminfo_get_equal_hashops`).
            if let ExprKind::Op(o) = &c.expr.kind {
                if st.ctx.env.collation_info(o.op.collation).is_some() && !crate::join::collations_agree(st, key.collation, o.op.collation) {
                    key.collation = o.op.collation;
                }
            }
            if !by.contains(&key) {
                by.push(key);
            }
            binary |= !c.hashes;
        }
        for read in reads {
            if is_volatile(&read) || !super::make::can_hash(st, &read) {
                return Ok(None);
            }
            if !by.contains(&read) {
                by.push(read);
            }
            binary = true;
        }
        let calls = o.rows;
        let mut plain = Vec::with_capacity(by.len());
        for e in &by {
            plain.push(self.p.plain(e)?);
        }
        let (distinct, guess) = join_size::groups(st, &self.from, &plain, calls)?;
        let found = remembered(i.input(), calls, if guess { calls } else { distinct }, st.ctx.options.hash_mem);
        let Input { cost, again, .. } = found.input;
        Ok(Some(Path {
            what: What::Remembered { input: i.clone(), by, binary },
            cost,
            again,
            keys: i.keys.clone(),
            checks: i.checks.clone(),
            searches: false,
            keeps_rows: false,
            goes_back: false,
            ..*i.as_ref()
        }))
    }

    /// The cheapest path of the right side of a semijoin with each of its rows once (PG `create_unique_path`).
    pub fn unique_path(&mut self, st: &PlannerState, rel: usize, special: usize) -> Result<Option<Rc<Path>>> {
        if let Some(known) = &self.rels[rel].unique {
            return Ok(known.clone());
        }
        let found = self.make_unique(st, rel, special)?.map(Rc::new);
        self.rels[rel].unique = Some(found.clone());
        Ok(found)
    }

    fn make_unique(&mut self, st: &PlannerState, rel: usize, special: usize) -> Result<Option<Path>> {
        let (Some(mut by), Some(input)) = (self.p.specials[special].unique.clone(), self.rels[rel].cheapest.clone()) else { return Ok(None) };
        if !input.needs.is_empty() || matches!(input.what, What::Nothing) {
            return Ok(None);
        }
        by.hashes &= st.ctx.options.enable_hashagg;
        if !by.sorts && !by.hashes {
            return Ok(None);
        }
        // What is equal to another one, or to a constant, does not count.
        let mut classes: Vec<usize> = Vec::new();
        let (mut exprs, mut ops) = (Vec::new(), Vec::new());
        for (e, op) in by.exprs.clone().iter().zip(&by.ops.clone()) {
            if let Some(facts) = self.p.ops.facts(st, *op).filter(|f| !f.families.is_empty()) {
                let collation = super::make::collation_of(e);
                let class = self.p.class_of(e, facts.right, &facts.families, collation);
                if self.p.classes.get(class).has_const || classes.contains(&class) {
                    by.same.push(e.clone());
                    continue;
                }
                classes.push(class);
            }
            exprs.push(e.clone());
            ops.push(*op);
        }
        if exprs.is_empty() {
            return Ok(None);
        }
        (by.exprs, by.ops) = (exprs, ops);
        // A condition above may have been made for any other member of a key's class. Those of this side are equal to
        // the key in every row, so they stay in the output.
        let side = self.rels[rel].relids;
        let side = side.minus(self.p.not_passed_on(side));
        for class in classes {
            for m in &self.p.classes.get(class).members {
                if !m.constant && !m.relids.is_empty() && m.relids.within(side) && !by.exprs.contains(&m.expr) && !by.same.contains(&m.expr) {
                    by.same.push(m.expr.clone());
                }
            }
        }
        let mut plain = Vec::with_capacity(by.exprs.len());
        for (e, op) in by.exprs.iter().zip(&by.ops) {
            plain.push((self.p.plain(e)?, crate::join::equality_families(st, *op)));
        }
        let rel = &self.rels[rel];
        let with = |by: super::problem::UniqueBy, how: Unique, rows: f64, cost: Cost, keys: Vec<Key>| Path {
            what: What::Unique { input: input.clone(), by, how },
            relids: rel.relids,
            rows,
            cost,
            again: cost,
            disabled: input.disabled,
            width: input.width,
            keys,
            needs: Relids::EMPTY,
            checks: Vec::new(),
            searches: false,
            keeps_rows: how == Unique::Already && input.keeps_rows,
            goes_back: false,
        };
        let entry = rel.relids.single().and_then(|id| self.p.entry(id));
        if entry.is_some_and(|e| crate::join::is_unique_by(st, &e.plan, &plain)) {
            return Ok(Some(with(by, Unique::Already, rel.rows, input.cost, input.keys.clone())));
        }
        let plain: Vec<BoundExpr> = plain.into_iter().map(|(e, _)| e).collect();
        let (groups, _) = join_size::groups(st, &self.from, &plain, rel.rows)?;
        let count = by.exprs.len();
        let sorted = by.sorts.then(|| {
            let size = SortSize { rows: rel.rows, width: input.width, kept: None, memory: st.ctx.options.work_mem };
            let mut cost = input.cost.sorted(size);
            cost.total += crate::cost::CPU_OPERATOR_COST * rel.rows * count as f64;
            cost
        });
        let fits = (input.width + 64.0) * groups <= st.ctx.options.hash_mem;
        let hashed = (by.hashes && fits).then(|| input.cost.hashed(rel.rows, groups, count, 0.0));
        let (how, cost) = match (sorted, hashed) {
            (Some(s), Some(h)) if h.total < s.total => (Unique::Hashed, h),
            (Some(s), _) => (Unique::Sorted, s),
            (None, Some(h)) => (Unique::Hashed, h),
            (None, None) => return Ok(None),
        };
        Ok(Some(with(by, how, groups, cost, Vec::new())))
    }
}

pub(crate) fn join_type(how: Match) -> JoinType {
    match how.plain() {
        Match::Left => JoinType::Left,
        Match::Right => JoinType::Right,
        Match::Full => JoinType::Full,
        Match::Semi => JoinType::Semi,
        Match::Anti => JoinType::Anti,
        _ => JoinType::Inner,
    }
}
