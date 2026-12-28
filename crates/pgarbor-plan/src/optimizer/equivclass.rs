//! Ported from PostgreSQL's `src/backend/optimizer/path/equivclass.c` under the PostgreSQL License (THIRD_PARTY_NOTICES.md).
//!
//! Which expressions are equal in every row.
//!
//! Each `a = b` that filters rows puts its operands in one class. The conditions are then made again from the classes:
//! every member is compared with the constant of its class, or with one member of each input of a join.
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use pgarbor_catalog::env::CatalogEnv;
use pgarbor_common::{Oid, Result};
use pgarbor_sql::ir::{BoundExpr, ExprKind, OpExpr};
use pgarbor_sql::predicate::strip_relabel;
use pgarbor_types::compare::has_default_comparison;
use pgarbor_types::TypeId;

use super::initsplan::{Clause, Problem, Special};
use super::relids::Relids;
use crate::context::PlannerState;
use crate::pushdown::is_volatile;

const BTREE: Oid = 403;
const EQUAL: i16 = 3;
const ARRAY_EQ_OPERATOR: Oid = 1070;
const RECORD_EQ_OPERATOR: Oid = 2988;

/// Whether PostgreSQL may read `x = x` as `x IS NOT NULL`: only for a strict operator that merge joins
/// (`op_mergejoinable`). Arrays and rows do only when their parts have a btree comparison. Else the operator stays, to
/// be run, and to fail or to answer false if it does.
pub(crate) fn may_test_null(env: &CatalogEnv, o: &OpExpr) -> bool {
    let container = matches!(o.op.op, ARRAY_EQ_OPERATOR | RECORD_EQ_OPERATOR);
    o.op.strict
        && env.operator_info(o.op.op).is_some_and(|i| i.can_merge)
        && !env.families_of(o.op.op, BTREE, EQUAL).is_empty()
        && (!container || o.args.first().is_some_and(|a| has_default_comparison(env, a.ty.oid)))
}

/// What the catalog says about an operator that a join could use.
#[derive(Clone, Debug)]
pub(crate) struct Facts {
    pub commutator: Oid,
    /// Btree families in which it is the equality. Empty if it cannot be used for a merge join.
    pub families: Rc<Vec<Oid>>,
    pub hashes: bool,
    pub left: Oid,
    pub right: Oid,
}

/// The operators the planner asked about, and what it learned.
#[derive(Debug, Default)]
pub(crate) struct Operators {
    facts: HashMap<Oid, Option<Rc<Facts>>>,
    equal: HashMap<(Oid, Oid, Oid), Option<Oid>>,
}

impl Operators {
    pub fn facts(&mut self, st: &PlannerState, op: Oid) -> Option<Rc<Facts>> {
        if let Some(known) = self.facts.get(&op) {
            return known.clone();
        }
        let env = st.ctx.env;
        let found = env.operator_info(op).map(|o| {
            let families = if o.can_merge { env.families_of(op, BTREE, EQUAL) } else { Vec::new() };
            Rc::new(Facts { commutator: o.commutator, families: Rc::new(families), hashes: o.can_hash, left: o.left, right: o.right })
        });
        self.facts.insert(op, found.clone());
        found
    }

    /// The equality of `family` for these operand types.
    pub fn equality(&mut self, env: &CatalogEnv, family: Oid, left: Oid, right: Oid) -> Option<Oid> {
        *self.equal.entry((family, left, right)).or_insert_with(|| {
            let of = |f| env.family_operators(f).into_iter().find(|e| e.purpose == b's' && e.strategy == EQUAL && (e.lefttype, e.righttype) == (left, right));
            of(family).map(|e| e.operator)
        })
    }

    /// The equality of hash family `family` for two values of type `ty`.
    pub fn hash_equality(&self, env: &CatalogEnv, family: Oid, ty: Oid) -> Option<Oid> {
        let found = env.family_operators(family).into_iter().find(|e| e.purpose == b's' && e.strategy == 1 && (e.lefttype, e.righttype) == (ty, ty));
        found.map(|e| e.operator)
    }
}

/// One of several equal expressions.
#[derive(Clone, Debug)]
pub(crate) struct Member {
    pub expr: BoundExpr,
    pub relids: Relids,
    pub constant: bool,
    /// The operand type of the operators that compare it.
    pub ty: Oid,
    /// For a constant: where it is equal to the others.
    pub domain: usize,
}

fn match_collation(o: &OpExpr) -> Oid {
    if o.op.collation != 0 {
        return o.op.collation;
    }
    o.args
        .iter()
        .find_map(|a| match &a.kind {
            ExprKind::Collate(c) if c.collation != 0 => Some(c.collation),
            _ => None,
        })
        .unwrap_or(0)
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Class {
    pub families: Rc<Vec<Oid>>,
    pub collation: Oid,
    /// Distinguishes non-ICU explicit collations (e.g. `C` 950 vs `POSIX` 951) whose `OpRef::collation` is normalized to 0.
    pub match_collation: Oid,
    pub members: Vec<Member>,
    /// The conditions it was made from.
    pub sources: Vec<usize>,
    /// Conditions made from it, by the two members and whether they stand for all others.
    derived: Vec<((usize, usize, bool), usize)>,
    /// Conditions made from it for a specific child rel (PG `create_join_clause` keeps child EMs distinct so one
    /// child's `column_equalities` does not dictate another child's operand order while sharing the parent's serial).
    derived_child: Vec<((usize, usize, usize, bool), usize)>,
    pub relids: Relids,
    pub has_const: bool,
    /// Its families have no operator for some pair of members.
    pub broken: bool,
    security: (u32, u32),
    merged: Option<usize>,
}

#[derive(Debug, Default)]
pub(crate) struct Classes {
    all: Vec<Class>,
    /// Those that were not merged into others, in the order in which they were made.
    pub live: Vec<usize>,
    /// Columns declared `NOT NULL`.
    pub not_null: HashSet<(u32, i16)>,
}

impl Classes {
    pub fn known(&self, mut id: usize) -> usize {
        while let Some(into) = self.all.get(id).and_then(|c| c.merged) {
            id = into;
        }
        id
    }

    pub fn get(&self, id: usize) -> &Class {
        &self.all[self.known(id)]
    }

    pub fn each(&self) -> impl Iterator<Item = (usize, &Class)> {
        self.live.iter().map(|id| (*id, &self.all[*id]))
    }

    fn change(&mut self, id: usize) -> &mut Class {
        let id = self.known(id);
        &mut self.all[id]
    }

    fn add(&mut self, class: Class) -> usize {
        self.all.push(class);
        self.live.push(self.all.len() - 1);
        self.all.len() - 1
    }
}

fn same(a: &BoundExpr, b: &BoundExpr) -> bool {
    strip_relabel(a) == strip_relabel(b)
}

/// `left op right`.
pub(crate) fn operation(env: &CatalogEnv, op: Oid, collation: Oid, left: BoundExpr, right: BoundExpr) -> Option<BoundExpr> {
    let op = crate::index::op_ref(env, op, collation)?;
    Some(BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op, args: vec![left, right] })), TypeId::BOOL))
}

impl Problem {
    /// Put the operands of an equality in a class (PG `process_equivalence`). Gives the condition back if it is still
    /// needed as it is.
    pub fn equate(&mut self, st: &PlannerState, mut clause: Clause, domain: usize) -> Result<Option<Clause>> {
        if clause.security > 0 && !crate::qual_order::leakproof(st.ctx.env, &clause.expr) {
            return Ok(Some(clause));
        }
        let ExprKind::Op(o) = &clause.expr.kind else { return Ok(Some(clause)) };
        let (op, collation) = (o.op.op, o.op.collation);
        let key_coll = match_collation(o);
        let Some((a, b)) = clause.operands().map(|(a, b)| (a.clone(), b.clone())) else { return Ok(Some(clause)) };
        if same(&a, &b) {
            if may_test_null(st.ctx.env, o) {
                // `x = x` only drops the rows in which x is NULL.
                let mut test = self.condition(st, Problem::not_null(a), clause.required);
                (test.filters, test.constant, test.security) = (clause.filters, clause.constant, clause.security);
                (test.incompatible, test.outer) = (clause.incompatible, clause.outer);
                clause = test;
            }
            return Ok(Some(clause));
        }
        let Some(facts) = self.ops.facts(st, op) else { return Ok(Some(clause)) };
        let (left, right, security) = (clause.left, clause.right, clause.security);
        let find = |classes: &Classes, e: &BoundExpr, ty: Oid| {
            classes.each().find_map(|(id, c)| {
                let known = c.families == clause.families && c.match_collation == key_coll;
                let at = c.members.iter().position(|m| m.ty == ty && (!m.constant || m.domain == domain) && same(&m.expr, e));
                at.filter(|_| known).map(|_| id)
            })
        };
        let first = find(&self.classes, &a, facts.left);
        let second = find(&self.classes, &b, facts.right);
        let new = |expr: BoundExpr, relids: Relids, ty: Oid| Member { expr, relids, constant: relids.is_empty(), ty, domain };
        let class = match (first, second) {
            (Some(one), Some(two)) if one == two => one,
            (Some(one), Some(two)) => {
                let gone = std::mem::take(&mut self.classes.all[two]);
                self.classes.all[two].merged = Some(one);
                self.classes.live.retain(|id| *id != two);
                let into = &mut self.classes.all[one];
                let offset = into.members.len();
                into.members.extend(gone.members);
                into.sources.extend(gone.sources);
                // PG `ec_add_derived_clauses(ec1, ec2->ec_derives_list)`: keep derived clauses, shifting member indices.
                into.derived.extend(gone.derived.into_iter().map(|((l, r, all), c)| ((l + offset, r + offset, all), c)));
                into.derived_child.extend(gone.derived_child.into_iter().map(|((rel, l, r, all), c)| ((rel, l + offset, r + offset, all), c)));
                into.relids = into.relids.or(gone.relids);
                into.has_const |= gone.has_const;
                into.security = (into.security.0.min(gone.security.0), into.security.1.max(gone.security.1));
                one
            }
            (Some(one), None) => {
                self.classes.all[one].members.push(new(b, right, facts.right));
                one
            }
            (None, Some(two)) => {
                self.classes.all[two].members.push(new(a, left, facts.left));
                two
            }
            (None, None) => self.classes.add(Class {
                families: clause.families.clone(),
                collation,
                match_collation: key_coll,
                members: vec![new(a, left, facts.left), new(b, right, facts.right)],
                security: (security, security),
                ..Class::default()
            }),
        };
        (clause.left_class, clause.right_class) = (Some(class), Some(class));
        self.clauses.push(clause);
        let source = self.clauses.len() - 1;
        let class = &mut self.classes.all[class];
        class.sources.push(source);
        class.relids = class.relids.or(left).or(right);
        class.has_const = class.members.iter().any(|m| m.constant);
        class.security = (class.security.0.min(security), class.security.1.max(security));
        Ok(None)
    }

    /// The classes of the operands of a merge join condition (PG `initialize_mergeclause_eclasses`).
    pub fn find_classes(&mut self, st: &PlannerState, clause: &mut Clause) {
        let Some((a, b)) = clause.operands().map(|(a, b)| (a.clone(), b.clone())) else { return };
        let ExprKind::Op(o) = &clause.expr.kind else { return };
        let (op, collation) = (o.op.op, o.op.collation);
        let key_coll = match_collation(o);
        let Some(facts) = self.ops.facts(st, op) else { return };
        clause.left_class = Some(self.class_of_with(&a, facts.left, &clause.families, collation, key_coll));
        clause.right_class = Some(self.class_of_with(&b, facts.right, &clause.families, collation, key_coll));
    }

    /// The class of an expression that rows are sorted by, if there is one.
    pub fn find_class(&self, e: &BoundExpr, ty: Oid, families: &Rc<Vec<Oid>>, collation: Oid) -> Option<usize> {
        self.classes.each().find_map(|(id, c)| {
            let known = c.families == *families && c.match_collation == collation;
            (known && c.members.iter().any(|m| m.ty == ty && (!m.constant || m.domain == 0) && same(&m.expr, e))).then_some(id)
        })
    }

    /// The same; a new one if there is none (PG `get_eclass_for_sort_expr`).
    pub fn class_of(&mut self, e: &BoundExpr, ty: Oid, families: &Rc<Vec<Oid>>, collation: Oid) -> usize {
        self.class_of_with(e, ty, families, collation, collation)
    }

    fn class_of_with(&mut self, e: &BoundExpr, ty: Oid, families: &Rc<Vec<Oid>>, collation: Oid, match_coll: Oid) -> usize {
        if let Some(known) = self.find_class(e, ty, families, match_coll) {
            return known;
        }
        let relids = self.relids(e);
        // A set-returning call gives each row of its set, whatever its arguments are.
        let constant = relids.is_empty() && !is_volatile(e) && !e.contains_srf();
        self.classes.add(Class {
            families: families.clone(),
            collation,
            match_collation: match_coll,
            members: vec![Member { expr: e.clone(), relids, constant, ty, domain: 0 }],
            relids,
            has_const: constant,
            ..Class::default()
        })
    }

    /// PG `select_equality_operator`.
    fn equality(&mut self, st: &PlannerState, class: usize, left: Oid, right: Oid) -> Option<Oid> {
        let (families, max) = {
            let c = self.classes.get(class);
            (c.families.clone(), c.security.1)
        };
        families.iter().find_map(|f| {
            let op = self.ops.equality(st.ctx.env, *f, left, right)?;
            (max == 0 || crate::qual_order::operator_leakproof(st.ctx.env, op)).then_some(op)
        })
    }

    /// The conditions on single entries that the classes imply (PG `generate_base_implied_equalities`).
    pub fn base_equalities(&mut self, st: &PlannerState) -> Result<()> {
        for id in self.classes.live.clone() {
            if self.classes.get(id).members.len() < 2 {
                continue;
            }
            if self.classes.get(id).has_const {
                self.equal_to_const(st, id)?;
            } else {
                self.equal_within_entries(st, id)?;
            }
            if self.classes.get(id).broken {
                // PG `generate_base_implied_equalities_broken`: a class with a constant restores all its sources.
                let has_const = self.classes.get(id).has_const;
                for source in self.classes.get(id).sources.clone() {
                    if has_const || self.clauses[source].required.len() < 2 {
                        self.assign_known(source)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn equal_to_const(&mut self, st: &PlannerState, id: usize) -> Result<()> {
        let class = self.classes.get(id).clone();
        // PG `equivclass.c:1295` (`generate_base_implied_equalities_const`): when an EC has
        // only two members and one source clause, redistribute the original source clause as-is
        // so operand order is preserved (e.g. `1 = (SubPlan 1)`, `1 = COALESCE((1))`).
        if let ([_, _], [source]) = (class.members.as_slice(), class.sources.as_slice()) {
            return self.assign_known(*source);
        }
        let literal = |m: &&Member| matches!(m.expr.kind, ExprKind::Const(_));
        let constants = || class.members.iter().filter(|m| m.constant);
        let Some(constant) = constants().find(literal).or_else(|| constants().next()) else { return Ok(()) };
        // `pushdown` moves single-relation quals ahead of join quals before `deconstruct`, so a
        // broken EC can hit a missing cross-type operator before deriving same-type `var = const`
        // predicates (equivclass:165, 236) or emit a duplicate source predicate (equivclass:188).
        // When any member lacks an equality operator with the constant, process same-type members
        // first and then order by lowest relid to match PG 18.7's derived predicates.
        let mut members: Vec<&Member> = class.members.iter().filter(|m| !std::ptr::eq(*m, constant)).collect();
        let has_missing = members.iter().any(|m| self.equality(st, id, m.ty, constant.ty).is_none());
        if has_missing {
            members.sort_by_key(|m| (m.ty != constant.ty, m.relids.iter().next().unwrap_or(u32::MAX)));
        }
        for m in members {
            let Some(op) = self.equality(st, id, m.ty, constant.ty) else {
                self.classes.change(id).broken = true;
                break;
            };
            let made = self.implied(st, op, class.collation, (m, constant), class.relids, class.security.0, m.constant)?;
            if let Some(clause) = made.filter(|c| !self.clauses[*c].families.is_empty()) {
                (self.clauses[clause].left_class, self.clauses[clause].right_class) = (Some(id), Some(id));
            }
        }
        Ok(())
    }

    fn equal_within_entries(&mut self, st: &PlannerState, id: usize) -> Result<()> {
        let class = self.classes.get(id).clone();
        let mut last: HashMap<Relids, &Member> = HashMap::new();
        for m in &class.members {
            if m.relids.len() != 1 {
                continue;
            }
            if let Some(before) = last.get(&m.relids) {
                let Some(op) = self.equality(st, id, before.ty, m.ty) else {
                    self.classes.change(id).broken = true;
                    break;
                };
                let made = self.implied(st, op, class.collation, (before, m), m.relids, class.security.0, false)?;
                if let Some(clause) = made.filter(|c| !self.clauses[*c].families.is_empty()) {
                    (self.clauses[clause].left_class, self.clauses[clause].right_class) = (Some(id), Some(id));
                }
            }
            last.insert(m.relids, m);
        }
        for m in &class.members {
            self.note_needed(&m.expr, class.relids);
        }
        Ok(())
    }

    /// PG `process_implied_equality`.
    fn implied(&mut self, st: &PlannerState, op: Oid, collation: Oid, of: (&Member, &Member), scope: Relids, security: u32, both_const: bool) -> Result<Option<usize>> {
        let Some(mut e) = operation(st.ctx.env, op, collation, of.0.expr.clone(), of.1.expr.clone()) else { return Ok(None) };
        if both_const {
            e = crate::simplify::simplify_node(st.ctx, e)?;
            if matches!(&e.kind, ExprKind::Const(pgarbor_types::Datum::Bool(true))) {
                return Ok(None);
            }
        }
        let named = self.relids(&e);
        let constant = named.is_empty();
        let required = if constant { self.domain_least(scope) } else { named };
        let mut clause = self.condition(st, e, required);
        (clause.constant, clause.security) = (constant, security);
        if required.len() > 1 {
            let e = clause.expr.clone();
            self.note_needed(&e, required);
        }
        self.assign(clause)?;
        Ok(Some(self.clauses.len() - 1))
    }

    /// Where a condition without columns is evaluated: before an outer join that may leave this part of the FROM clause
    /// (PG `get_join_domain_min_rels`).
    pub fn domain_least(&self, domain: Relids) -> Relids {
        if domain == self.base.or(self.outer) {
            return domain;
        }
        let movable = self.specials.iter().filter(|s| s.kind == super::initsplan::Kind::Left && s.id != 0);
        movable.fold(domain, |d, s| if d.has(s.id) { d.without(s.id).minus(s.right) } else { d })
    }

    /// The condition that compares two members of a class (PG `create_join_clause`).
    fn compare(&mut self, st: &PlannerState, id: usize, op: Oid, pair: (usize, usize), for_all: bool) -> Option<usize> {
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
    fn compare_for(&mut self, st: &PlannerState, child: Option<usize>, id: usize, op: Oid, pair: (usize, usize), for_all: bool) -> Option<usize> {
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
                self.class_equalities_for(st, child, id, join, outer, inner, &mut out);
            }
        }
        out
    }

    /// The same for one class.
    pub fn class_equalities(&mut self, st: &PlannerState, id: usize, join: Relids, outer: Relids, inner: Relids, out: &mut Vec<usize>) {
        self.class_equalities_for(st, None, id, join, outer, inner, out);
    }

    fn class_equalities_for(&mut self, st: &PlannerState, child: Option<usize>, id: usize, join: Relids, outer: Relids, inner: Relids, out: &mut Vec<usize>) {
        let class = self.classes.get(id);
        if class.has_const || class.members.len() < 2 {
            return;
        }
        let from = out.len();
        if !class.broken && self.join_equalities_of(st, child, id, join, outer, inner, out).is_none() {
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
    fn join_equalities_of(&mut self, st: &PlannerState, child: Option<usize>, id: usize, join: Relids, outer: Relids, inner: Relids, out: &mut Vec<usize>) -> Option<()> {
        // PG `equivclass.c:1796`: only plain Vars (possibly relabeled) earn the Var score bonus;
        // a PlaceHolderVar (`Computed`) is not a Var, so base columns beat lateral PHVs.
        let is_plain_var = |e: &BoundExpr| match &strip_relabel(e).kind {
            ExprKind::Column(c) => self.computed(super::relids::NullSets::entry(c.rt_index), c.attnum).is_none(),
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
    pub(super) fn not_passed_on(&self, rel: Relids) -> Relids {
        let done = self.specials.iter().filter(|s| {
            s.kind == super::initsplan::Kind::Semi && s.min_left.within(rel) && s.min_right.within(rel) && !rel.within(s.right)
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
        let semi = || self.specials.iter().filter(|s| s.kind == super::initsplan::Kind::Semi && !s.right.has(entry));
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
            let has = |item: &BoundExpr| c.members.iter().any(|m| super::relnode::equal(&m.expr, item));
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
    pub(super) fn reconsider_waiting(&mut self, st: &PlannerState) -> Result<()> {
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
                if let ExprKind::Coalesce(args) = &strip_relabel(&m.expr).kind {
                    if let [x, y] = args.as_slice() {
                        merged.push((class, at, x.clone(), y.clone()));
                    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{PlanContext, PlanOptions};
    use pgarbor_catalog::testing;

    #[test]
    fn merging_classes_preserves_derived_clauses_with_shifted_indices() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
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
        let mut p = Problem {
            level: 0,
            entries: Vec::new(),
            nulls: super::super::relids::NullSets::new(),
            base: Relids::EMPTY,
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
        let col = |rt: u32, att: i16| BoundExpr::column(0, rt, att, TypeId::INT4);
        let eq = |l: BoundExpr, r: BoundExpr| -> Result<BoundExpr> {
            operation(&env, 96, 0, l, r).ok_or_else(|| pgarbor_common::PgError::internal("missing int4 ="))
        };
        let c1 = p.condition(&st, eq(col(1, 1), col(2, 1))?, Relids::one(1).or(Relids::one(2)));
        let c2 = p.condition(&st, eq(col(3, 1), col(4, 1))?, Relids::one(3).or(Relids::one(4)));
        assert!(p.equate(&st, c1, 0)?.is_none());
        assert!(p.equate(&st, c2, 0)?.is_none());
        // Seed a derived clause on class 1 referencing members (0, 1) of class 1.
        let seeded = p.compare(&st, 1, 96, (0, 1), true);
        assert!(seeded.is_some());
        let bridge = p.condition(&st, eq(col(2, 1), col(3, 1))?, Relids::one(2).or(Relids::one(3)));
        assert!(p.equate(&st, bridge, 0)?.is_none());
        let merged = p.classes.get(0);
        assert_eq!(merged.members.len(), 4);
        assert!(merged.derived.iter().any(|((l, r, all), c)| (*l, *r, *all) == (2, 3, true) && Some(*c) == seeded));
        assert_eq!(p.compare(&st, 0, 96, (2, 3), true), seeded);
        Ok(())
    }

    fn setup_int8_aliases() -> Result<(pgarbor_catalog::env::CatalogEnv, [Oid; 2], [Oid; 4])> {
        use pgarbor_catalog::ddl::ext_spec::{DefItem, DefVal, OpClassItemSpec, QName};
        use pgarbor_types::names::TypeName;

        let (mut kv, env) = testing::bootstrapped()?;
        let tn = |name: &str| TypeName {
            schema: if name == "int8" { None } else { Some("public".to_string()) },
            name: name.to_string(),
            quoted: false,
            typmods: Vec::new(),
            deferred_typmod: None,
            array_dims: 0,
            interval_range: None,
        };
        let def = |name: &str, value: Option<DefVal>| DefItem { name: name.to_string(), value, pos: None, arg_pos: None };
        let qn = |name: &str| QName { schema: Some("public".to_string()), name: name.to_string() };
        let mut a1 = 0;
        let mut a2 = 0;
        let mut ops = [0; 4];
        let mk_io = |name: &str, arg: Oid, ret: Oid, body: &str| pgarbor_catalog::model::Function {
            oid: 0,
            name: name.to_string(),
            namespace: 2200,
            owner: 10,
            kind: pgarbor_catalog::model::FuncKind::Function,
            language: 12,
            args: vec![pgarbor_catalog::model::FuncArg {
                name: String::new(),
                type_oid: arg,
                mode: pgarbor_catalog::model::ArgMode::In,
                default: None,
            }],
            ret,
            retset: false,
            volatility: pgarbor_catalog::model::FuncVolatility::Immutable,
            strict: true,
            security_definer: false,
            leakproof: false,
            parallel: b's',
            cost: 1.0,
            rows: 0.0,
            support: 0,
            body: body.to_string(),
            probin: None,
            sql_body: None,
            extensions: Vec::new(),
            config: Vec::new(),
            acl: None,
            depends_on: Vec::new(),
        };
        let (_, env) = testing::run(&mut kv, &env, |t| {
            let s1 = t.create_shell_type(&qn("int8alias1"))?;
            let s2 = t.create_shell_type(&qn("int8alias2"))?;
            t.create_function(&mk_io("int8alias1in", 2275, s1, "int8in"), false)?;
            t.create_function(&mk_io("int8alias1out", s1, 2275, "int8out"), false)?;
            t.create_function(&mk_io("int8alias2in", 2275, s2, "int8in"), false)?;
            t.create_function(&mk_io("int8alias2out", s2, 2275, "int8out"), false)?;
            let mk_type = |in_fn: &str, out_fn: &str| vec![
                def("input", Some(DefVal::Oper(qn(in_fn)))),
                def("output", Some(DefVal::Oper(qn(out_fn)))),
                def("like", Some(DefVal::Type { tn: tn("int8"), setof: false, qname: None })),
            ];
            a1 = t.create_base_type(&qn("int8alias1"), &mk_type("int8alias1in", "int8alias1out"))?;
            a2 = t.create_base_type(&qn("int8alias2"), &mk_type("int8alias2in", "int8alias2out"))?;
            let mk_eq_fn = |name: &str, l: Oid, r: Oid| {
                let mut f = mk_io(name, l, 16, "int8eq");
                f.args.push(pgarbor_catalog::model::FuncArg {
                    name: String::new(),
                    type_oid: r,
                    mode: pgarbor_catalog::model::ArgMode::In,
                    default: None,
                });
                f
            };
            t.create_function(&mk_eq_fn("int8alias1eq", a1, a1), false)?;
            t.create_function(&mk_eq_fn("int8alias2eq", a2, a2), false)?;
            t.create_function(&mk_eq_fn("int8alias1eq", 20, a1), false)?;
            t.create_function(&mk_eq_fn("int8alias1eq", a1, a2), false)?;
            let mk_eq = |proc_name: &str, l: &str, r: &str| vec![
                def("procedure", Some(DefVal::Oper(qn(proc_name)))),
                def("leftarg", Some(DefVal::Type { tn: tn(l), setof: false, qname: None })),
                def("rightarg", Some(DefVal::Type { tn: tn(r), setof: false, qname: None })),
                def("merges", None),
            ];
            ops[0] = t.create_operator(&qn("="), &mk_eq("int8alias1eq", "int8alias1", "int8alias1"))?;
            ops[1] = t.create_operator(&qn("="), &mk_eq("int8alias2eq", "int8alias2", "int8alias2"))?;
            ops[2] = t.create_operator(&qn("="), &mk_eq("int8alias1eq", "int8", "int8alias1"))?;
            ops[3] = t.create_operator(&qn("="), &mk_eq("int8alias1eq", "int8alias1", "int8alias2"))?;
            let fam = QName { schema: Some("pg_catalog".to_string()), name: "integer_ops".to_string() };
            let items: Vec<OpClassItemSpec> = [
                ("int8alias1", "int8alias1"),
                ("int8alias2", "int8alias2"),
                ("int8", "int8alias1"),
                ("int8alias1", "int8alias2"),
            ]
            .into_iter()
            .map(|(l, r)| OpClassItemSpec::Operator {
                number: i32::from(EQUAL),
                op: qn("="),
                types: Some((Some(tn(l)), Some(tn(r)))),
                order_family: None,
            })
            .collect();
            t.alter_opfamily_add(&fam, "btree", &items)?;
            Ok(())
        })?;
        Ok((env, [a1, a2], ops))
    }

    #[test]
    fn broken_const_class_derives_same_type_without_duplicating_source() -> Result<()> {
        let (env, [a1, a2], [_op_a1_a1, _op_a2_a2, op_i8_a1, op_a1_a2]) = setup_int8_aliases()?;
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
        let blank_problem = || Problem {
            level: 0,
            entries: (0..=2).map(|rt| Some(super::super::initsplan::Entry {
                plan: crate::logical::LogicalPlan {
                    node: crate::logical::LogicalNode::Scan(Box::new(crate::logical::LogicalScan {
                        rt_index: rt,
                        source: crate::logical::ScanSource::OneRow,
                        quals: Vec::new(),
                        policies: Vec::new(),
                        with_rowid: false,
                        system: Vec::new(),
                        reads: None,
                    })),
                    vars: Vec::new(),
                    out: Vec::new(),
                    rels: vec![rt],
                    level: 0,
                },
                quals: Vec::new(),
                joins: Vec::new(),
                nulled_by: Relids::EMPTY,
                reads: Vec::new(),
                reads_directly: Relids::EMPTY,
                reads_all: Relids::EMPTY,
                read_by: Relids::EMPTY,
                rows: 1.0,
                node: None,
                others: Vec::new(),
                partial: Vec::new(),
                inherits: false,
            })).collect(),
            nulls: super::super::relids::NullSets::new(),
            base: Relids::one(1).or(Relids::one(2)),
            outer: Relids::EMPTY,
            specials: Vec::new(),
            fixed: Relids::EMPTY,
            clauses: Vec::new(),
            domains: vec![Relids::one(1).or(Relids::one(2))],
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
            limits: (8, 8),
            shares: None,
            view: None,
        };
        let col = |rt: u32, att: i16, ty: Oid| BoundExpr::column(0, rt, att, TypeId::of(ty));
        let binop = |op: Oid, l: BoundExpr, r: BoundExpr| -> Result<BoundExpr> {
            operation(&env, op, 0, l, r).ok_or_else(|| pgarbor_common::PgError::internal("missing op"))
        };

        // equivclass:165 with `'42'::int8 = x1` processed before `ff = x1`:
        // must derive `ff = '42'::int8` on rel 1.
        let mut p165 = blank_problem();
        let c_const = p165.condition(&st, binop(op_i8_a1, BoundExpr::constant(pgarbor_types::Datum::Int8(42), TypeId::INT8), col(2, 2, a1))?, Relids::one(2));
        let c_join = p165.condition(&st, binop(op_i8_a1, col(1, 1, 20), col(2, 2, a1))?, Relids::one(1).or(Relids::one(2)));
        assert!(p165.equate(&st, c_const, 0)?.is_none());
        assert!(p165.equate(&st, c_join, 0)?.is_none());
        p165.base_equalities(&st)?;
        let rel1_quals: Vec<&BoundExpr> = p165.entry(1).map(|e| e.quals.iter().map(|q| &p165.clauses[*q].expr).collect()).unwrap_or_default();
        assert_eq!(rel1_quals.len(), 1);
        assert!(matches!(&rel1_quals[0].kind, ExprKind::Op(o) if o.args[0] == col(1, 1, 20)));

        // equivclass:188 with `x1 = '42'::int8alias2` processed before `ff = x1`:
        // must NOT duplicate `x1 = '42'::int8alias2` on rel 2.
        let mut p188 = blank_problem();
        let c_const = p188.condition(&st, binop(op_a1_a2, col(2, 2, a1), BoundExpr::constant(pgarbor_types::Datum::Int8(42), TypeId::of(a2)))?, Relids::one(2));
        let c_join = p188.condition(&st, binop(op_i8_a1, col(1, 1, 20), col(2, 2, a1))?, Relids::one(1).or(Relids::one(2)));
        assert!(p188.equate(&st, c_const, 0)?.is_none());
        assert!(p188.equate(&st, c_join, 0)?.is_none());
        p188.base_equalities(&st)?;
        assert_eq!(p188.entry(2).map(|e| e.quals.len()).unwrap_or(0), 1);

        // equivclass:236 with `ec1.ff = 42` and `ec1.ff = ec1.f1` processed before `ss1.x = ec1.f1`:
        // must derive `ss1.x = 42` on rel 2.
        let mut p236 = blank_problem();
        let c1 = p236.condition(&st, binop(410, col(1, 1, 20), BoundExpr::constant(pgarbor_types::Datum::Int8(42), TypeId::INT8))?, Relids::one(1));
        let c2 = p236.condition(&st, binop(op_i8_a1, col(1, 1, 20), col(1, 2, a1))?, Relids::one(1));
        let c3 = p236.condition(&st, binop(op_i8_a1, col(2, 1, 20), col(1, 2, a1))?, Relids::one(1).or(Relids::one(2)));
        assert!(p236.equate(&st, c1, 0)?.is_none());
        assert!(p236.equate(&st, c2, 0)?.is_none());
        assert!(p236.equate(&st, c3, 0)?.is_none());
        p236.base_equalities(&st)?;
        assert_eq!(p236.entry(2).map(|e| e.quals.len()).unwrap_or(0), 1);
        Ok(())
    }

    fn blank_ec_problem(entries_len: usize, base: Relids) -> Problem {
        let entries = (0..entries_len)
            .map(|rt| {
                Some(super::super::initsplan::Entry {
                    plan: crate::logical::LogicalPlan {
                        node: crate::logical::LogicalNode::Scan(Box::new(crate::logical::LogicalScan {
                            rt_index: rt as u32,
                            source: crate::logical::ScanSource::OneRow,
                            quals: Vec::new(),
                            policies: Vec::new(),
                            with_rowid: false,
                            system: Vec::new(),
                            reads: None,
                        })),
                        vars: Vec::new(),
                        out: Vec::new(),
                        rels: vec![rt as u32],
                        level: 0,
                    },
                    quals: Vec::new(),
                    joins: Vec::new(),
                    nulled_by: Relids::EMPTY,
                    reads: Vec::new(),
                    reads_directly: Relids::EMPTY,
                    reads_all: Relids::EMPTY,
                    read_by: Relids::EMPTY,
                    rows: 1.0,
                    node: None,
                    others: Vec::new(),
                    partial: Vec::new(),
                    inherits: false,
                })
            })
            .collect();
        Problem {
            level: 0,
            entries,
            nulls: super::super::relids::NullSets::new(),
            base,
            outer: Relids::EMPTY,
            specials: Vec::new(),
            fixed: Relids::EMPTY,
            clauses: Vec::new(),
            domains: vec![base],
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
            limits: (8, 8),
            shares: None,
            view: None,
        }
    }

    #[test]
    fn child_compare_isolates_operand_order_and_shares_parent_serial() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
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
        let base = Relids::one(1).with(2).with(3).with(4);
        let mut p = blank_ec_problem(5, base);
        let col = |rt: u32, att: i16| BoundExpr::column(0, rt, att, TypeId::INT4);
        let eq = |l: BoundExpr, r: BoundExpr| -> Result<BoundExpr> {
            operation(&env, 96, 0, l, r).ok_or_else(|| pgarbor_common::PgError::internal("missing int4 ="))
        };
        let c1 = p.condition(&st, eq(col(1, 1), col(2, 1))?, Relids::one(1).with(2));
        let c2 = p.condition(&st, eq(col(3, 1), col(4, 1))?, Relids::one(3).with(4));
        assert!(p.equate(&st, c1, 0)?.is_none());
        assert!(p.equate(&st, c2, 0)?.is_none());

        let c_child_a = p.compare_for(&st, Some(10), 1, 96, (0, 1), true).expect("child 10 clause");
        let c_child_b = p.compare_for(&st, Some(20), 1, 96, (1, 0), true).expect("child 20 clause");
        assert_ne!(c_child_a, c_child_b);
        assert_eq!(p.clauses[c_child_a].serial, p.clauses[c_child_b].serial);
        assert_eq!(p.clauses[c_child_a].operands(), Some((&col(3, 1), &col(4, 1))));
        assert_eq!(p.clauses[c_child_b].operands(), Some((&col(4, 1), &col(3, 1))));

        let bridge = p.condition(&st, eq(col(2, 1), col(3, 1))?, Relids::one(2).with(3));
        assert!(p.equate(&st, bridge, 0)?.is_none());
        let merged = p.classes.get(0);
        assert!(merged.derived_child.iter().any(|((rel, l, r, all), c)| (*rel, *l, *r, *all) == (10, 2, 3, true) && *c == c_child_a));
        assert!(merged.derived_child.iter().any(|((rel, l, r, all), c)| (*rel, *l, *r, *all) == (20, 3, 2, true) && *c == c_child_b));
        assert_eq!(p.compare_for(&st, Some(10), 0, 96, (2, 3), true), Some(c_child_a));
        assert_eq!(p.compare_for(&st, Some(20), 0, 96, (3, 2), true), Some(c_child_b));
        Ok(())
    }

    #[test]
    fn join_equalities_for_others_reuses_source_and_child_skips_multirel_inner() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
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
        let base = Relids::one(1).with(2).with(3).with(4);
        let mut p = blank_ec_problem(5, base);
        let col = |rt: u32, att: i16| BoundExpr::column(0, rt, att, TypeId::INT4);
        let eq = |l: BoundExpr, r: BoundExpr| -> Result<BoundExpr> {
            operation(&env, 96, 0, l, r).ok_or_else(|| pgarbor_common::PgError::internal("missing int4 ="))
        };
        // Source clause orders col(1, 1) before col(3, 1); `others` pairing is (3, 1) and must reuse the source.
        let c13 = p.condition(&st, eq(col(1, 1), col(3, 1))?, Relids::one(1).with(3));
        let c12 = p.condition(&st, eq(col(1, 1), col(2, 1))?, Relids::one(1).with(2));
        assert!(p.equate(&st, c13, 0)?.is_none());
        assert!(p.equate(&st, c12, 0)?.is_none());
        // Multi-rel member referencing inner rel 2 and rel 3 (models a PHV like COALESCE(t2.a, t1.b)).
        let multi = BoundExpr::new(
            ExprKind::Op(Box::new(pgarbor_sql::ir::OpExpr {
                op: pgarbor_sql::ir::OpRef {
                    op: 551,
                    proc: 177,
                    name: "+".to_string(),
                    volatility: pgarbor_types::catalog_data::Volatility::Immutable,
                    strict: true,
                    collation: 0,
                },
                args: vec![col(2, 1), col(3, 1)],
            })),
            TypeId::INT4,
        );
        let c_multi = p.condition(&st, eq(col(1, 1), multi.clone())?, Relids::one(1).with(2).with(3));
        assert!(p.equate(&st, c_multi, 0)?.is_none());

        let (outer, inner) = (Relids::one(1), Relids::one(2));
        let join = Relids::one(1).with(2).with(3);
        let child_out = p.join_equalities_for(&st, Some(7), join, outer, inner, false);
        assert!(child_out.iter().all(|c| p.clauses[*c].operands().is_some_and(|(l, r)| l != &multi && r != &multi)));
        let reused = child_out.iter().find(|c| p.clauses[**c].operands() == Some((&col(1, 1), &col(3, 1))));
        assert!(reused.is_some(), "expected source clause (1, 3) reused in original order");
        assert_eq!(p.clauses[*reused.unwrap()].made_for, None);

        let parent_out = p.join_equalities_for(&st, None, join, outer, inner, false);
        assert!(parent_out.iter().any(|c| p.clauses[*c].operands().is_some_and(|(l, r)| l == &multi || r == &multi)));
        Ok(())
    }

    #[test]
    fn equal_to_const_preserves_single_multi_rel_source_clause_order() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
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
        let base = Relids::one(1).with(2);
        let mut p = blank_ec_problem(3, base);
        let c1 = BoundExpr::constant(pgarbor_types::Datum::Int4(1), TypeId::INT4);
        let coalesce = BoundExpr::new(
            ExprKind::Coalesce(vec![BoundExpr::column(0, 2, 1, TypeId::INT4)]),
            TypeId::INT4,
        );
        let expr = operation(&env, 96, 0, c1.clone(), coalesce.clone())
            .ok_or_else(|| pgarbor_common::PgError::internal("missing int4 ="))?;
        let mut clause = p.condition(&st, expr, base);
        clause.filters = true;
        assert!(p.equate(&st, clause, 0)?.is_none());
        p.base_equalities(&st)?;
        let e1_joins = &p.entry(1).expect("entry 1").joins;
        assert_eq!(e1_joins.len(), 1);
        assert_eq!(p.clauses[e1_joins[0]].operands(), Some((&c1, &coalesce)));
        Ok(())
    }
}
