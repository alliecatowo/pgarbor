//! Distribution of join tree qualifications into [`Problem`] clauses.

use super::*;

impl Problem {
    pub(super) fn distribute(&mut self, st: &PlannerState, items: &mut [Item], i: usize) -> Result<()> {
        let item = &mut items[i];
        let mut quals = std::mem::take(&mut item.moved_up);
        quals.append(&mut item.quals);
        let (scope, keeps) = (item.scope, item.keeps);
        let mut special = None;
        let mut join = None;
        let mut may_postpone = false;
        if let Some((kind, id)) = item.kind.filter(|(kind, _)| *kind != Kind::Inner) {
            let (left, right, inner) = (item.left, item.right, item.inner);
            let found = self.special(st, (left, right), inner, kind, id, &quals)?;
            if kind != Kind::Semi {
                join = Some(found.min_left.or(found.min_right));
            }
            if kind == Kind::Left && found.strict {
                may_postpone = true;
                join = join.map(|j| j.or(found.below_left).or(found.below_right));
            }
            special = Some(found);
        }
        if items[i].kind.is_none() {
            let named = quals.iter().fold(Relids::EMPTY, |all, q| all.or(self.relids(q)));
            for below in self.specials.iter().filter(|s| s.id != 0 && scope.has(s.id) && named.meets(s.right)) {
                self.fixed = self.fixed.with(below.id);
            }
        }
        for q in quals {
            let place = Place {
                item: i,
                special: special.as_ref(),
                scope,
                join,
                keeps,
                incompatible: Relids::EMPTY,
                equivalence: true,
                has_clone: false,
                is_clone: false,
                may_postpone,
            };
            self.add_condition(st, items, q, &place)?;
        }
        if let Some(special) = special {
            items[i].special = Some(special.clone());
            self.specials.push(special);
        }
        Ok(())
    }

    /// The conditions of a left join that may change places with others: one version of each for every order (PG
    /// `deconstruct_distribute_oj_quals`).
    pub(super) fn distribute_postponed(&mut self, st: &PlannerState, items: &mut [Item], i: usize) -> Result<()> {
        let quals = std::mem::take(&mut items[i].postponed);
        let Some(id) = items[i].special.as_ref().map(|s| s.id) else { return Ok(()) };
        // Joins further up have been added to it since.
        let Some(own) = self.specials.iter().find(|s| s.id == id).cloned() else { return Ok(()) };
        let scope = own.left.or(own.right).with(own.id);
        let join = own.min_left.or(own.min_right);
        let base = |special, scope, join| Place {
            item: i,
            special,
            scope,
            join: Some(join),
            keeps: own.left,
            incompatible: Relids::EMPTY,
            equivalence: true,
            has_clone: false,
            is_clone: false,
            may_postpone: false,
        };
        let (above, below) = (own.above_right, own.below_left);
        if above.is_empty() && below.is_empty() {
            for q in quals {
                self.add_condition(st, items, q, &base(Some(&own), scope, join))?;
            }
            return Ok(());
        }
        let mut quals = quals;
        if !below.is_empty() {
            quals = self.renull_all(quals, None, Relids::EMPTY, below)?;
        }
        let mut incompatible = below.or(above).with(own.id);
        let mut done = Relids::EMPTY;
        let serial = self.last_serial;
        for other in 0..items.len() {
            let Some(sj) = items[other].special.clone() else { continue };
            let (is_below, is_above) = (below.has(sj.id), above.has(sj.id));
            if !is_below && !is_above && sj.id != own.id {
                continue;
            }
            self.last_serial = serial;
            if is_above {
                quals = self.renull_all(quals, Some(own.left), Relids::one(sj.id), Relids::EMPTY)?;
                incompatible = incompatible.without(sj.id);
            }
            let (mut here, mut needs) = (scope.or(done), join.or(done));
            if is_above {
                here = here.with(sj.id);
                needs = needs.with(sj.id).without(own.id);
            }
            let first = done.is_empty();
            for q in &quals {
                let place = Place {
                    item: other,
                    incompatible,
                    equivalence: first,
                    has_clone: first,
                    is_clone: !first,
                    ..base(Some(&own), here, needs)
                };
                self.add_condition(st, items, q.clone(), &place)?;
            }
            if is_below {
                quals = self.renull_all(quals, Some(sj.right), Relids::one(sj.id), Relids::EMPTY)?;
                incompatible = incompatible.without(sj.id);
            }
            done = done.with(sj.id);
        }
        Ok(())
    }

    fn renull_all(&mut self, quals: Vec<BoundExpr>, of: Option<Relids>, with: Relids, without: Relids) -> Result<Vec<BoundExpr>> {
        quals.into_iter().map(|q| self.renull(q, of, with, without)).collect()
    }

    /// What an outer join or semijoin needs on its sides (PG `make_outerjoininfo`).
    fn special(&mut self, st: &PlannerState, sides: (Relids, Relids), inner: Relids, kind: Kind, id: u32, quals: &[BoundExpr]) -> Result<Special> {
        let (left, right) = sides;
        let mut out = Special {
            kind,
            id,
            min_left: left,
            read_left: Relids::EMPTY,
            min_right: right,
            left,
            right,
            above_left: Relids::EMPTY,
            above_right: Relids::EMPTY,
            below_left: Relids::EMPTY,
            below_right: Relids::EMPTY,
            strict: false,
            unique: None,
        };
        if kind == Kind::Semi {
            out.unique = self.unique_by(st, right, quals)?;
        }
        if kind == Kind::Full {
            return Ok(out);
        }
        let named = quals.iter().fold(Relids::EMPTY, |all, q| all.or(self.relids(q)));
        let strict = self.not_all_null(quals)?;
        out.strict = strict.meets(left);
        let mut min_left = named.and(left);
        out.read_left = min_left;
        let mut min_right = named.or(inner).and(right);
        let (mut below_left, mut below_right) = (Relids::EMPTY, Relids::EMPTY);
        let half = matches!(kind, Kind::Semi | Kind::Anti);
        for other in &self.specials {
            let whole = other.left.or(other.right);
            let whole = if other.id != 0 { whole.with(other.id) } else { whole };
            if other.kind == Kind::Full {
                if left.meets(other.left.or(other.right)) {
                    min_left = min_left.or(whole);
                }
                if right.meets(other.left.or(other.right)) {
                    min_right = min_right.or(whole);
                }
                continue;
            }
            // An expression computed above the other join does not move below it.
            let stuck = other.id != 0 && self.reads_computed_with(quals, other.id);
            if left.meets(other.right) {
                if named.meets(other.right) && (stuck || half || !strict.meets(other.min_right)) {
                    min_left = min_left.or(whole);
                } else if kind == Kind::Left && other.kind == Kind::Left && strict.meets(other.min_right) && !named.meets(other.left) {
                    min_left = min_left.without(other.id);
                    below_left = below_left.with(other.id);
                }
            }
            if right.meets(other.right) {
                let other_half = matches!(other.kind, Kind::Semi | Kind::Anti);
                let stuck = stuck || self.fixed.has(other.id);
                if named.meets(other.right) || !named.meets(other.min_left) || stuck || half || other_half || !other.strict {
                    min_right = min_right.or(whole);
                } else if kind == Kind::Left && other.kind == Kind::Left {
                    min_right = min_right.without(other.id);
                    below_right = below_right.with(other.id);
                }
            }
        }
        for c in &self.computed {
            if c.within.within(right) {
                min_right = min_right.or(c.at);
            }
        }
        out.min_left = if min_left.is_empty() { left } else { min_left };
        out.min_right = if min_right.is_empty() { right } else { min_right };
        out.below_left = below_left.minus(out.min_left);
        out.below_right = below_right.minus(out.min_right);
        for other in &mut self.specials {
            if other.id == 0 {
                continue;
            }
            if out.below_left.has(other.id) {
                other.above_left = other.above_left.with(id);
            } else if out.below_right.has(other.id) {
                other.above_right = other.above_right.with(id);
            }
        }
        Ok(out)
    }

    /// Whether `quals` name an expression that is computed with the join `id` done.
    fn reads_computed_with(&self, quals: &[BoundExpr], id: u32) -> bool {
        let mut columns = Vec::new();
        quals.iter().for_each(|q| q.collect_columns(0, &mut columns));
        columns.iter().any(|c| self.computed(NullSets::entry(c.rt_index), c.attnum).is_some_and(|c| c.at.has(id)))
    }

    /// The expressions of the right side of a semijoin that its condition compares with the left side, if that is all the
    /// condition does (PG `compute_semijoin_info`).
    fn unique_by(&mut self, st: &PlannerState, right: Relids, quals: &[BoundExpr]) -> Result<Option<UniqueBy>> {
        let mut out = UniqueBy { exprs: Vec::new(), ops: Vec::new(), sorts: true, hashes: true, same: Vec::new() };
        for q in quals {
            let all = self.relids(q);
            if !all.meets(right) || all.within(right) {
                if is_volatile(q) {
                    return Ok(None);
                }
                continue;
            }
            let ExprKind::Op(o) = &q.kind else { return Ok(None) };
            let [a, b] = o.args.as_slice() else { return Ok(None) };
            let (left_ids, right_ids) = (self.relids(a), self.relids(b));
            let (op, e) = if !right_ids.is_empty() && right_ids.within(right) && !left_ids.meets(right) {
                (o.op.op, b)
            } else if !left_ids.is_empty() && left_ids.within(right) && !right_ids.meets(right) {
                match self.ops.facts(st, o.op.op).map(|f| f.commutator).filter(|c| *c != 0) {
                    Some(op) => (op, a),
                    None => return Ok(None),
                }
            } else {
                return Ok(None);
            };
            let facts = self.ops.facts(st, op);
            out.sorts &= facts.as_ref().is_some_and(|f| !f.families.is_empty());
            out.hashes &= facts.as_ref().is_some_and(|f| f.hashes);
            if !(out.sorts || out.hashes) || is_volatile(e) {
                return Ok(None);
            }
            out.ops.push(op);
            // Rows are made unique as the condition tells them apart.
            // A comparison without a collation, or with conflicting ones, is left to fail where it runs.
            let collated = st.ctx.env.collation_info(o.op.collation).is_some();
            let agree = !collated || crate::join::collations_agree(st, e.collation, o.op.collation);
            out.exprs.push(if agree { e.clone() } else { sort_key(e, o.op.collation) });
        }
        Ok((!out.exprs.is_empty()).then_some(out))
    }

    // -----------------------------------------------------------------------------------------
    // Conditions
    // -----------------------------------------------------------------------------------------

    /// A condition whose fate is not decided yet.
    pub fn condition(&mut self, st: &PlannerState, expr: BoundExpr, required: Relids) -> Clause {
        self.last_serial += 1;
        let relids = self.relids(&expr);
        let mut clause = Clause {
            relids,
            required: if required.is_empty() { relids } else { required },
            incompatible: Relids::EMPTY,
            outer: Relids::EMPTY,
            filters: true,
            has_clone: false,
            is_clone: false,
            constant: false,
            security: self.security,
            left: Relids::EMPTY,
            right: Relids::EMPTY,
            joins: false,
            families: Rc::default(),
            hashes: false,
            left_class: None,
            right_class: None,
            made_for: None,
            serial: self.last_serial,
            selectivity: None,
            expr,
        };
        if let Some((a, b)) = clause.operands() {
            let (left, right) = (self.relids(a), self.relids(b));
            clause.joins = !left.is_empty() && !right.is_empty() && !left.meets(right);
            (clause.left, clause.right) = (left, right);
            if let ExprKind::Op(o) = &clause.expr.kind {
                // PG `check_hashjoinable`: what a sub-plan runs is not looked into.
                let volatile = clause.expr.is_volatile_around_sublinks();
                if let Some(facts) = self.ops.facts(st, o.op.op).filter(|_| !volatile) {
                    clause.families = facts.families.clone();
                    clause.hashes = facts.hashes && clause.joins;
                }
            }
        }
        clause
    }

    fn add_condition(&mut self, st: &PlannerState, items: &mut [Item], expr: BoundExpr, place: &Place<'_>) -> Result<()> {
        let named = self.relids(&expr);
        if !named.within(place.scope) {
            let mut up = items[place.item].parent;
            while let Some(i) = up {
                if named.within(items[i].scope) {
                    items[i].moved_up.push(expr);
                    return Ok(());
                }
                up = items[i].parent;
            }
            return Err(PgError::internal("failed to postpone qual containing lateral reference"));
        }
        if place.join.is_some_and(|j| !named.within(j)) {
            return Err(PgError::internal("JOIN qualification cannot refer to other relations"));
        }
        let domain = items[place.item].domain;
        let mut required = named;
        let mut constant = false;
        if named.is_empty() {
            if let Some(join) = place.join {
                required = join;
            } else if is_volatile(&expr) {
                required = place.scope;
            } else {
                required = if domain == 0 { self.domains[0] } else { self.domain_least(place.scope) };
                constant = true;
            }
        }
        let of_outer = required.meets(place.keeps);
        if of_outer {
            if place.may_postpone {
                items[place.item].postponed.push(expr);
                return Ok(());
            }
            required = place.join.unwrap_or(required);
        } else if self.is_known_null(&expr) {
            return Ok(());
        }
        let mut clause = self.condition(st, expr, required);
        clause.filters = !of_outer;
        clause.constant = constant;
        clause.incompatible = place.incompatible;
        clause.outer = place.keeps;
        // A qual from above a Semi/Anti join whose required relids meet the join's RHS (e.g. via
        // a PHV spanning the Semi/Anti join, PG `join:11608`) must not be pushed down into that RHS.
        if place.special.is_none_or(|sp| !matches!(sp.kind, Kind::Semi | Kind::Anti)) {
            for s in &self.specials {
                if matches!(s.kind, Kind::Semi | Kind::Anti)
                    && s.min_left.within(place.scope)
                    && s.min_right.within(place.scope)
                    && required.meets(s.min_right)
                {
                    clause.outer = clause.outer.or(s.right);
                }
            }
        }
        clause.has_clone = place.has_clone;
        clause.is_clone = place.is_clone;
        if required.len() > 1 {
            let at = if place.is_clone { required.and(self.base) } else { required };
            let expr = clause.expr.clone();
            self.note_needed(&expr, at);
        }
        // A condition that reads nothing of this level gates the join as it stands: a class of two such values would
        // have no relation left to compare them at.
        if clause.families.is_empty() || named.is_empty() {
            return self.assign(clause);
        }
        if !of_outer {
            if place.equivalence && !clause.outer.meets(required) {
                match self.equate(st, clause, domain)? {
                    None => return Ok(()),
                    Some(left) => clause = left,
                }
            }
            if !clause.families.is_empty() {
                self.find_classes(st, &mut clause);
            }
            return self.assign(clause);
        }
        if clause.joins {
            self.find_classes(st, &mut clause);
            let (left, right) = (clause.left, clause.right);
            if let Some(special) = place.special {
                let side = if left.within(place.keeps) && !right.meets(place.keeps) {
                    Some(0)
                } else if right.within(place.keeps) && !left.meets(place.keeps) {
                    Some(1)
                } else if special.kind == Kind::Full {
                    Some(2)
                } else {
                    None
                };
                if let Some(side) = side {
                    self.clauses.push(clause);
                    self.waiting[side].push((self.clauses.len() - 1, special.clone()));
                    return Ok(());
                }
            }
        }
        self.assign(clause)
    }

    /// Whether `x IS NULL` holds since an antijoin keeps only the rows without a partner (PG
    /// `check_redundant_nullability_qual`).
    fn is_known_null(&self, e: &BoundExpr) -> bool {
        let Some(rt_index) = forced_null(e) else { return false };
        let joins = self.nulls.joins(rt_index);
        self.specials.iter().any(|s| s.kind == Kind::Anti && s.id != 0 && joins.has(s.id))
    }

    /// Whether the join of `outer` and `inner` into `joined` is where an antijoin that was written as a left join is made.
    pub fn is_left_join_anti(&self, joined: Relids, outer: Relids, inner: Relids) -> bool {
        self.specials.iter().any(|s| s.kind == Kind::Anti && s.id != 0 && joined.has(s.id) && !outer.has(s.id) && !inner.has(s.id))
    }

    /// Give a condition to the entries it needs (PG `distribute_restrictinfo_to_rels`).
    pub fn assign(&mut self, clause: Clause) -> Result<()> {
        self.clauses.push(clause);
        let id = self.clauses.len() - 1;
        self.assign_known(id)
    }

    pub fn assign_known(&mut self, id: usize) -> Result<()> {
        match self.is_decided(id) {
            Some(true) => return Ok(()),
            Some(false) => {
                self.clauses[id].expr = BoundExpr::bool_const(false);
                self.clauses[id].security = 0;
            }
            None => {}
        }
        let required = self.clauses[id].required;
        if let Some(entry) = required.single() {
            match self.entry_mut(entry) {
                Some(e) => e.quals.push(id),
                None => return Err(PgError::internal("a condition on an unknown range entry")),
            }
            return Ok(());
        }
        for entry in required.and(self.base).iter() {
            if let Some(e) = self.entry_mut(entry) {
                e.joins.push(id);
            }
        }
        Ok(())
    }

    /// What a test for NULL of a column that cannot be NULL is in every row (PG `restriction_is_always_true` and
    /// `restriction_is_always_false`).
    fn is_decided(&self, id: usize) -> Option<bool> {
        let clause = &self.clauses[id];
        if clause.has_clone || clause.is_clone {
            return None;
        }
        let of = |e: &BoundExpr| match &e.kind {
            ExprKind::NullTest(t) if !t.row_semantics && self.never_null(&t.arg) => Some(!t.is_null),
            _ => None,
        };
        match &clause.expr.kind {
            ExprKind::Bool(b) if b.op == BoolOp::Or => {
                if b.args.iter().any(|a| of(a) == Some(true)) {
                    Some(true)
                } else if b.args.iter().all(|a| of(a) == Some(false)) {
                    Some(false)
                } else {
                    None
                }
            }
            _ => of(&clause.expr),
        }
    }

    pub(crate) fn never_null(&self, e: &BoundExpr) -> bool {
        let ExprKind::Column(c) = &e.kind else { return false };
        if c.levels_up != 0 || !self.nulls.joins(c.rt_index).is_empty() {
            return false;
        }
        self.classes.not_null.contains(&(NullSets::entry(c.rt_index), c.attnum))
    }

    /// The expression `x IS NOT NULL` for `x = x`.
    pub fn not_null(e: BoundExpr) -> BoundExpr {
        BoundExpr::new(ExprKind::NullTest(Box::new(NullTest { arg: e, is_null: false, row_semantics: false })), TypeId::BOOL)
    }

    /// Which entries have to be joined first because others read their columns (PG `create_lateral_join_info`).
    pub fn note_lateral(&mut self) {
        let ids: Vec<u32> = self.base.iter().collect();
        for &id in &ids {
            let Some(e) = self.entry(id) else { continue };
            let reads = e.reads.iter().fold(Relids::EMPTY, |all, r| all.or(self.relids(r)));
            let reads = reads.and(self.base);
            if let Some(e) = self.entry_mut(id) {
                (e.reads_directly, e.reads_all, e.read_by) = (reads, reads, Relids::EMPTY);
            }
        }
        let computed: Vec<(Relids, Relids)> = self.computed.iter().filter(|c| !c.reads.is_empty()).map(|c| (c.at, c.reads.and(self.base))).collect();
        for (at, reads) in computed {
            let alone = at.single();
            for id in at.and(self.base).iter() {
                if let Some(e) = self.entry_mut(id) {
                    e.reads_all = e.reads_all.or(reads);
                    if alone.is_some() {
                        e.reads_directly = e.reads_directly.or(reads);
                    }
                }
            }
        }
        for &id in &ids {
            let Some(reads) = self.entry(id).map(|e| e.reads_all).filter(|r| !r.is_empty()) else { continue };
            for other in &ids {
                if let Some(e) = self.entry_mut(*other).filter(|e| e.reads_all.has(id)) {
                    e.reads_all = e.reads_all.or(reads);
                }
            }
        }
        for &id in &ids {
            let Some(reads) = self.entry(id).map(|e| e.reads_all) else { continue };
            for other in reads.iter() {
                if let Some(e) = self.entry_mut(other) {
                    e.read_by = e.read_by.with(id);
                }
            }
        }
    }
}
