//! Partitions that cannot have a row a query asks for (PG `prune_append_rel_partitions`).
//!
//! Only conditions that compare a key column with a constant count. A partition stays unless its bound and the conditions
//! contradict each other, so what is not understood here costs a scan and nothing else.
use std::cmp::Ordering;
use std::collections::HashSet;

use pgarbor_catalog::index_am;
use pgarbor_catalog::model::Relation;
use pgarbor_catalog::partition::{self, KeyItem, RangeDatum, ResolvedBound};
use pgarbor_common::{Oid, Result};
use pgarbor_sql::ir::{BoolOp, BoundExpr, ExprKind, OpExpr};
use pgarbor_sql::predicate::strip_relabel;
use pgarbor_types::{oids, Datum, TypeId};

use crate::context::PlannerState;
use crate::inherit::{attribute_map, map_columns};
use crate::simplify::{fold_call, split_conjuncts};

/// `pg_collation` row `default`.
const DEFAULT_COLLATION: Oid = 100;
/// So many combinations of values given for the key columns are looked at.
const MOST_KEYS: usize = 1000;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Test {
    Lt,
    Le,
    Eq,
    Ge,
    Gt,
}

impl Test {
    fn named(op: &str) -> Option<Test> {
        Some(match op {
            "<" => Test::Lt,
            "<=" => Test::Le,
            "=" => Test::Eq,
            ">=" => Test::Ge,
            ">" => Test::Gt,
            _ => return None,
        })
    }

    /// The same test with its sides exchanged.
    fn turned(self) -> Test {
        match self {
            Test::Lt => Test::Gt,
            Test::Le => Test::Ge,
            Test::Eq => Test::Eq,
            Test::Ge => Test::Le,
            Test::Gt => Test::Lt,
        }
    }

    fn holds(self, o: Ordering) -> bool {
        match self {
            Test::Lt => o == Ordering::Less,
            Test::Le => o != Ordering::Greater,
            Test::Eq => o == Ordering::Equal,
            Test::Ge => o != Ordering::Less,
            Test::Gt => o == Ordering::Greater,
        }
    }
}

/// What the conditions say about one key column.
#[derive(Clone, Debug, Default)]
struct Wanted {
    /// It has one of these values.
    among: Option<Vec<Datum>>,
    tests: Vec<(Test, Datum)>,
    null: bool,
    not_null: bool,
}

struct Key<'a> {
    rel: &'a Relation,
    rt: u32,
    attnums: Vec<i16>,
    items: Vec<KeyItem>,
    orders: Vec<(TypeId, Oid)>,
}

/// The tables of the tree below `parent` whose rows cannot pass `quals`, conditions on range entry `rt`.
pub(crate) fn excluded(st: &mut PlannerState, parent: &Relation, rt: u32, quals: &[BoundExpr]) -> Result<HashSet<Oid>> {
    let mut out = HashSet::new();
    let quals: Vec<BoundExpr> = quals.iter().cloned().flat_map(split_conjuncts).collect();
    exclude(st, parent, rt, &quals, &mut out)?;
    Ok(out)
}

fn exclude(st: &mut PlannerState, parent: &Relation, rt: u32, quals: &[BoundExpr], out: &mut HashSet<Oid>) -> Result<()> {
    pgarbor_common::stack::check()?;
    let Some(key) = &parent.partition_key else { return Ok(()) };
    let env = st.ctx.env;
    let snap = env.snapshot().clone();
    let types = partition::key_types(parent);
    let key = Key {
        rel: parent,
        rt,
        attnums: key.columns.clone(),
        items: partition::key_items(env, parent),
        orders: partition::key_orders(env, parent),
    };
    let mut bounds = Vec::new();
    for (oid, bound) in partition::partitions_of(&snap, parent.oid)? {
        bounds.push((oid, bound.resolve(env, &types)?));
    }
    for (oid, bound) in &bounds {
        let Some(child) = snap.relation(*oid) else { continue };
        if !matches(st, &key, bound, &bounds, quals)? {
            out.extend(snap.inheritance_tree(*oid));
        } else if child.partition_key.is_some() {
            let map = attribute_map(parent, child);
            let below = quals.iter().map(|q| map_columns(q.clone(), rt, &map)).collect::<Result<Vec<_>>>()?;
            exclude(st, child, rt, &below, out)?;
        }
    }
    Ok(())
}

/// Whether a row of the partition with `bound` can pass all of `quals`.
fn matches(st: &mut PlannerState, key: &Key<'_>, bound: &ResolvedBound, all: &[(Oid, ResolvedBound)], quals: &[BoundExpr]) -> Result<bool> {
    let mut wanted = vec![Wanted::default(); key.attnums.len()];
    for q in quals {
        if q.is_false_const() || q.is_null_const() {
            return Ok(false);
        }
        if let ExprKind::Bool(b) = &q.kind {
            if b.op == BoolOp::Or {
                let mut any = false;
                for arm in &b.args {
                    any = any || matches(st, key, bound, all, &split_conjuncts(arm.clone()))?;
                }
                if !any {
                    return Ok(false);
                }
            }
            continue;
        }
        // Each value stands for itself, without regard to the other conditions, as PostgreSQL has it.
        // Only a clause on the key constrains the partitions: `nextval(...) = ANY (...)` has none.
        let on_key = matches!(&q.kind, ExprKind::ScalarArrayOp(s) if key.position(&s.left).is_some());
        if let Some(arms) = one_by_one(q).filter(|_| on_key) {
            let mut any = false;
            for arm in arms {
                any = any || matches(st, key, bound, all, &[arm])?;
            }
            if !any {
                return Ok(false);
            }
            continue;
        }
        key.note(st, q, &mut wanted)?;
    }
    if wanted.iter().any(|w| w.null && (w.not_null || w.among.is_some() || !w.tests.is_empty())) {
        return Ok(false);
    }
    match bound {
        ResolvedBound::List(values) => {
            for v in values {
                if key.passes(st, 0, v, &wanted[0])? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        ResolvedBound::Range { lower, upper } => key.in_range(st, lower, upper, &wanted),
        ResolvedBound::Hash { .. } => {
            let Some(rows) = key.rows(st, &wanted)? else { return Ok(true) };
            for row in &rows {
                if key.accepted(st, bound, row)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        ResolvedBound::Default => {
            let Some(rows) = key.rows(st, &wanted)? else { return Ok(true) };
            for row in &rows {
                let mut elsewhere = false;
                for (_, other) in all {
                    elsewhere = elsewhere || key.accepted(st, other, row)?;
                }
                if !elsewhere {
                    return Ok(true);
                }
            }
            Ok(false)
        }
    }
}

/// `a = ANY (constants)` as the comparisons with each of them. None is with NULL, which no row passes.
fn one_by_one(q: &BoundExpr) -> Option<Vec<BoundExpr>> {
    let ExprKind::ScalarArrayOp(s) = &q.kind else { return None };
    if !s.use_or || s.op.name != "=" {
        return None;
    }
    // A NULL arm is dropped only when the operator is strict: a non-strict one may match a NULL.
    if !s.op.strict {
        return None;
    }
    let values: Vec<BoundExpr> = match &strip_relabel(&s.right).kind {
        ExprKind::Const(Datum::Array(a)) => a.items.iter().map(|d| BoundExpr::constant(d.clone(), TypeId::of(a.elem))).collect(),
        ExprKind::Array(a) => a.elements.iter().map(|e| strip_relabel(e).clone()).collect(),
        _ => return None,
    };
    if !values.iter().all(|v| matches!(v.kind, ExprKind::Const(_))) {
        return None;
    }
    let compared = |v: BoundExpr| {
        let op = OpExpr { op: s.op.clone(), args: vec![s.left.clone(), v] };
        BoundExpr::new(ExprKind::Op(Box::new(op)), TypeId::BOOL)
    };
    Some(values.into_iter().filter(|v| !v.is_null_const()).map(compared).collect())
}

impl Key<'_> {
    /// Which key column `e` is.
    fn position(&self, e: &BoundExpr) -> Option<usize> {
        let ExprKind::Column(c) = &strip_relabel(e).kind else { return None };
        if c.levels_up != 0 || c.rt_index != self.rt || c.attnum <= 0 {
            return None;
        }
        self.attnums.iter().position(|a| *a == c.attnum)
    }

    /// `value` as one of key column `i`, if the operator orders both as the key does.
    fn value(&self, st: &PlannerState, i: usize, value: &Datum, ty: TypeId, op: Oid, collation: Oid) -> Option<Datum> {
        let item = self.items.get(i)?;
        let method = partition::key_method(self.rel.partition_key.as_ref()?);
        let usual = index_am::default_opclass(st.ctx.env, item.ty.oid, method).unwrap_or(0) == item.opclass;
        // An operator without a collation of its own uses the default one.
        let collation = if collation == 0 { DEFAULT_COLLATION } else { collation };
        if op >= pgarbor_common::FIRST_NORMAL_OID || !usual || (item.collation != 0 && collation != item.collation) {
            return None;
        }
        // A table of an older build has its rows in byte order (`placed_by_collation`), so what a comparison
        // of the collation says tells nothing about the partition that holds a row.
        if self.orders.get(i).is_some_and(|&(_, placed)| placed != item.collation) {
            return None;
        }
        let whole = match value {
            Datum::Int2(n) => Some(i64::from(*n)),
            Datum::Int4(n) => Some(i64::from(*n)),
            Datum::Int8(n) => Some(*n),
            _ => None,
        };
        let text = |oid: Oid| matches!(oid, oids::TEXT | oids::VARCHAR);
        match (item.ty.oid, whole) {
            _ if ty.oid == item.ty.oid => Some(value.clone()),
            (oids::INT2, Some(n)) => i16::try_from(n).ok().map(Datum::Int2),
            (oids::INT4, Some(n)) => i32::try_from(n).ok().map(Datum::Int4),
            (oids::INT8, Some(n)) => Some(Datum::Int8(n)),
            (key, _) if text(key) && text(ty.oid) => Some(value.clone()),
            _ => None,
        }
    }

    /// Add what `q` says about the key columns to `wanted`.
    fn note(&self, st: &PlannerState, q: &BoundExpr, wanted: &mut [Wanted]) -> Result<()> {
        match &q.kind {
            ExprKind::Op(o) => {
                let ([a, b], Some(test)) = (o.args.as_slice(), Test::named(&o.op.name)) else { return Ok(()) };
                let (i, other, test) = match (self.position(a), self.position(b)) {
                    (Some(i), None) => (i, b, test),
                    (None, Some(i)) => (i, a, test.turned()),
                    _ => return Ok(()),
                };
                let other = strip_relabel(other);
                let ExprKind::Const(value) = &other.kind else { return Ok(()) };
                if value.is_null() {
                    return Ok(());
                }
                let Some(value) = self.value(st, i, value, other.ty, o.op.op, o.op.collation) else { return Ok(()) };
                wanted[i].not_null = true;
                if test == Test::Eq && wanted[i].among.is_none() {
                    wanted[i].among = Some(vec![value]);
                } else {
                    wanted[i].tests.push((test, value));
                }
            }
            ExprKind::NullTest(t) if !t.row_semantics => {
                if let Some(i) = self.position(&t.arg) {
                    wanted[i].null |= t.is_null;
                    wanted[i].not_null |= !t.is_null;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn compare(&self, st: &PlannerState, i: usize, a: &Datum, b: &Datum) -> Result<Ordering> {
        partition::cmp_key(st.ctx.env, &self.orders, i, a, b)
    }

    /// Whether key column `i` may have the value `v`.
    fn passes(&self, st: &PlannerState, i: usize, v: &Datum, wanted: &Wanted) -> Result<bool> {
        if v.is_null() {
            return Ok(!wanted.not_null);
        }
        if wanted.null {
            return Ok(false);
        }
        for (test, value) in &wanted.tests {
            if !test.holds(self.compare(st, i, v, value)?) {
                return Ok(false);
            }
        }
        let Some(among) = &wanted.among else { return Ok(true) };
        for value in among {
            if self.compare(st, i, v, value)? == Ordering::Equal {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The values the first key columns can have, as long as they are given, for at most `columns` of them.
    fn given(&self, st: &PlannerState, wanted: &[Wanted], columns: usize) -> Result<Vec<Vec<Datum>>> {
        let mut rows: Vec<Vec<Datum>> = vec![Vec::new()];
        for (i, w) in wanted.iter().enumerate().take(columns) {
            let values = match &w.among {
                _ if w.null => vec![Datum::Null],
                Some(among) => among.clone(),
                None => break,
            };
            let mut kept = Vec::with_capacity(values.len());
            for v in values {
                if v.is_null() || self.passes(st, i, &v, w)? {
                    kept.push(v);
                }
            }
            if rows.len() * kept.len() > MOST_KEYS {
                break;
            }
            rows = rows.iter().flat_map(|row| kept.iter().map(|v| row.iter().cloned().chain([v.clone()]).collect())).collect();
        }
        Ok(rows)
    }

    /// All keys the conditions allow, if they give all columns.
    fn rows(&self, st: &PlannerState, wanted: &[Wanted]) -> Result<Option<Vec<Vec<Datum>>>> {
        if wanted.iter().any(|w| !w.null && w.among.is_none()) {
            return Ok(None);
        }
        let rows = self.given(st, wanted, wanted.len())?;
        Ok(rows.iter().all(|r| r.len() == wanted.len()).then_some(rows))
    }

    fn accepted(&self, st: &mut PlannerState, bound: &ResolvedBound, row: &[Datum]) -> Result<bool> {
        let hash = match bound {
            ResolvedBound::Hash { .. } => match self.hash(st, row)? {
                Some(hash) => hash,
                // It cannot be told: the partition stays.
                None => return Ok(true),
            },
            _ => 0,
        };
        partition::bound_accepts(st.ctx.env, &self.orders, bound, row, &mut || Ok(hash))
    }

    /// `compute_partition_hash_value`.
    fn hash(&self, st: &mut PlannerState, row: &[Datum]) -> Result<Option<u64>> {
        let mut hash = 0u64;
        for (v, (ty, collation)) in row.iter().zip(&self.orders).filter(|(v, _)| !v.is_null()) {
            let Some(func) = partition::hash_extended_proc(st.ctx.env, ty.oid) else { return Ok(None) };
            let args = [
                BoundExpr::constant(v.clone(), *ty),
                BoundExpr::constant(Datum::Int8(partition::HASH_PARTITION_SEED as i64), TypeId::INT8),
            ];
            let Some(Datum::Int8(h)) = fold_call(st.ctx, func, *collation, &args, TypeId::INT8)? else { return Ok(None) };
            hash = partition::hash_combine64(hash, h as u64);
        }
        Ok(Some(hash))
    }

    /// Whether a key from `lower` up to but not including `upper` can pass the conditions.
    fn in_range(&self, st: &PlannerState, lower: &[RangeDatum], upper: &[RangeDatum], wanted: &[Wanted]) -> Result<bool> {
        // Rows with a NULL in the key are in the default partition.
        if wanted.iter().any(|w| w.null) {
            return Ok(false);
        }
        for row in self.given(st, wanted, wanted.len())? {
            let n = row.len();
            let (low, high) = (self.against(st, &row, lower)?, self.against(st, &row, upper)?);
            if low == Ordering::Less || high == Ordering::Greater || (n == wanted.len() && high == Ordering::Equal) {
                continue;
            }
            let Some(next) = wanted.get(n) else { return Ok(true) };
            // The bounds say something about the next column if the columns before it are all equal to them.
            let mut possible = true;
            if low == Ordering::Equal {
                possible &= match lower.get(n) {
                    Some(RangeDatum::Value(from)) => self.allows(st, n, next, from, Test::Ge)?,
                    Some(RangeDatum::MaxValue) => false,
                    _ => true,
                };
            }
            if high == Ordering::Equal {
                // Keys with the value of the bound itself may be in the range if there is a later column. PostgreSQL does
                // not look at the bound of that.
                let itself = n + 1 < upper.len();
                possible &= match upper.get(n) {
                    Some(RangeDatum::Value(to)) => self.allows(st, n, next, to, if itself { Test::Le } else { Test::Lt })?,
                    Some(RangeDatum::MinValue) => false,
                    _ => true,
                };
            }
            if possible {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The first columns of a key against those of a bound.
    fn against(&self, st: &PlannerState, row: &[Datum], bound: &[RangeDatum]) -> Result<Ordering> {
        for (i, (v, b)) in row.iter().zip(bound).enumerate() {
            let o = match b {
                RangeDatum::MinValue => Ordering::Greater,
                RangeDatum::MaxValue => Ordering::Less,
                RangeDatum::Value(b) => self.compare(st, i, v, b)?,
            };
            if o != Ordering::Equal {
                return Ok(o);
            }
        }
        Ok(Ordering::Equal)
    }

    /// Whether a value of column `i` that is `side` of `bound` can pass each of the conditions.
    fn allows(&self, st: &PlannerState, i: usize, wanted: &Wanted, bound: &Datum, side: Test) -> Result<bool> {
        for (test, value) in &wanted.tests {
            let o = self.compare(st, i, value, bound)?;
            let possible = match (side, test) {
                (Test::Ge, Test::Lt) => o == Ordering::Greater,
                (Test::Ge, Test::Le | Test::Eq) => o != Ordering::Less,
                (Test::Lt, Test::Gt | Test::Ge | Test::Eq) | (Test::Le, Test::Gt) => o == Ordering::Less,
                (Test::Le, Test::Ge | Test::Eq) => o != Ordering::Greater,
                _ => true,
            };
            if !possible {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
