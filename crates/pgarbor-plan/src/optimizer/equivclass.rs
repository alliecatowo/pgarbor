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

use super::initsplan::{Clause, Problem};
use super::relids::Relids;
use crate::context::PlannerState;
use crate::pushdown::is_volatile;

struct ImpliedEq<'a> { op: Oid, collation: Oid, of: (&'a Member, &'a Member), scope: Relids, security: u32, both_const: bool }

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
            let made = self.implied(st, ImpliedEq { op, collation: class.collation, of: (m, constant), scope: class.relids, security: class.security.0, both_const: m.constant })?;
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
                let made = self.implied(st, ImpliedEq { op, collation: class.collation, of: (before, m), scope: m.relids, security: class.security.0, both_const: false })?;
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
    fn implied(&mut self, st: &PlannerState, eq: ImpliedEq<'_>) -> Result<Option<usize>> {
        let ImpliedEq { op, collation, of, scope, security, both_const } = eq;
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
}

#[path = "equivclass_join.rs"]
mod equivclass_join;

#[cfg(test)]
#[path = "equivclass_tests.rs"]
mod tests;
