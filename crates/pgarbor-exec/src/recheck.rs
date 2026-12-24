//! EvalPlanQual for `LockRows` (PG: `execMain.c` `EvalPlanQualNext`): when a row was locked in a later version than
//! the query read, the plan below runs again with one row from each table: the version just locked, or for a table
//! that is not locked the row the output row was made from.
//!
//! PostgreSQL builds a second executor state for that. Here the output row of the plan holds the whole row of every
//! table it joins (plan.rs: a scan produces all columns, a join both its sides), so [`Recheck`] takes it apart from the
//! top down, tests each scan's and join's conditions on the parts and puts them together again.
use std::rc::Rc;

use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_plan::plan::{JoinType, NodeKind, PlanNode};
use pgarbor_sql::ir::{BoundExpr, ExprKind, OpRef};
use pgarbor_types::{compare, Datum, TypeId};

use crate::eval::{eval, eval_opt_qual, eval_qual};
use crate::runtime::{Executor, Row};

/// How to run one node again for a single row of each table.
#[derive(Debug)]
pub enum Recheck {
    /// A table scan: its conditions, and the slot of its row identity if it has one.
    Scan { quals: Vec<BoundExpr>, rowid: Option<usize> },
    /// Scans of the members of an inheritance tree, by table. `rowid` tells which one a row is from.
    Members { members: Vec<(Oid, Recheck)>, rowid: usize },
    Filter { input: Box<Recheck>, predicate: BoundExpr },
    /// `from[i]` says where the output has slot `i` of the input. An expression over slots it does not have keeps its
    /// value (`None`).
    Project { input: Box<Recheck>, exprs: Vec<Option<BoundExpr>>, from: Vec<Option<Place>> },
    /// One row made of no table: what it reads of the queries around it may have changed.
    Result { exprs: Vec<BoundExpr>, filter: Option<BoundExpr> },
    Join(Box<Join>),
    /// Any other source: PostgreSQL takes the row it had (`ROW_MARK_COPY`).
    Kept,
    /// Rows of the table are not in the output row, so the plan cannot run again.
    Unknown,
}

/// Where the output of a projection has a slot of its input.
#[derive(Clone, Copy, Debug)]
pub enum Place {
    Slot(usize),
    /// The second field of the record in this slot: the row identity in `ROW(member, rowid)`.
    Identity(usize),
}

#[derive(Debug)]
pub struct Join {
    join_type: JoinType,
    outer: Recheck,
    inner: Recheck,
    outer_width: usize,
    /// What the inner side of a nested loop reads of the outer row.
    params: Option<Vec<BoundExpr>>,
    keys: Vec<JoinKey>,
    qual: Option<BoundExpr>,
}

#[derive(Debug)]
struct JoinKey {
    outer: BoundExpr,
    inner: BoundExpr,
    /// `None`: the order of the type decides, as in a merge join.
    op: Option<OpRef>,
}

impl Recheck {
    pub(crate) fn of(node: &PlanNode) -> Recheck {
        let scan = |conds: Vec<BoundExpr>, filter: &Option<BoundExpr>, with_rowid: bool, system: usize| Recheck::Scan {
            quals: conds.into_iter().chain(filter.clone()).collect(),
            rowid: with_rowid.then(|| node.width().checked_sub(1 + system)).flatten(),
        };
        let join = |join_type, outer: &PlanNode, inner: &PlanNode, params: Option<Vec<BoundExpr>>, keys, qual: &Option<BoundExpr>| {
            if matches!(join_type, JoinType::Semi | JoinType::Anti) {
                return Recheck::Unknown;
            }
            Recheck::Join(Box::new(Join {
                join_type,
                outer: Recheck::of(outer),
                inner: Recheck::of(inner),
                outer_width: outer.width(),
                params,
                keys,
                qual: qual.clone(),
            }))
        };
        match &node.kind {
            NodeKind::SeqScan(s) => scan(s.tid.iter().map(|t| t.cond()).collect(), &s.filter, s.with_rowid, s.system.len()),
            NodeKind::IndexScan(s) => scan(s.index_cond.clone(), &s.filter, s.with_rowid, s.system.len()),
            NodeKind::BitmapHeapScan(s) => scan(s.recheck.clone(), &s.filter, s.with_rowid, s.system.len()),
            NodeKind::Append(a) => Recheck::members(&a.children).unwrap_or(Recheck::Kept),
            NodeKind::Filter(f) => {
                Recheck::Filter { input: Box::new(Recheck::of(&f.input)), predicate: f.predicate.clone() }
            }
            NodeKind::Project(p) => {
                let input = Recheck::of(&p.input);
                let from: Vec<Option<Place>> = (0..p.input.width()).map(|slot| place_of(&p.exprs, slot)).collect();
                let made_anew = matches!(input, Recheck::Result { .. });
                let lost = |slot: usize| !made_anew && from.get(slot).is_none_or(Option::is_none);
                // A condition on a column that did not come up cannot be tested again.
                if matches!(input, Recheck::Kept) || (0..from.len()).any(|slot| lost(slot) && input.tests(slot)) {
                    return Recheck::Kept;
                }
                let reads_lost = |e: &BoundExpr| e.any(&mut |x| matches!(&x.kind, ExprKind::InputRef(i) if lost(*i as usize)));
                let exprs = p.exprs.iter().map(|e| (!reads_lost(e)).then(|| e.clone())).collect();
                Recheck::Project { input: Box::new(input), exprs, from }
            }
            NodeKind::Result(r) => Recheck::Result { exprs: r.exprs.clone(), filter: r.one_time_filter.clone() },
            NodeKind::Sort(n) => Recheck::of(&n.input),
            NodeKind::Materialize(n) => Recheck::of(&n.input),
            NodeKind::Memoize(n) => Recheck::of(&n.input),
            NodeKind::LockRows(n) => Recheck::of(&n.input),
            NodeKind::NestedLoop(n) => {
                join(n.join_type, &n.outer, &n.inner, Some(n.inner_params.clone()), Vec::new(), &n.qual)
            }
            NodeKind::HashJoin(n) => {
                let sides = n.outer_keys.iter().zip(&n.inner_keys).zip(&n.eq_ops);
                let keys = sides.map(|((o, i), op)| JoinKey { outer: o.clone(), inner: i.clone(), op: Some(op.clone()) });
                join(n.join_type, &n.outer, &n.inner, None, keys.collect(), &n.qual)
            }
            NodeKind::MergeJoin(n) => {
                let sides = n.left_keys.iter().zip(&n.right_keys);
                let keys = sides.map(|(o, i)| JoinKey { outer: o.expr.clone(), inner: i.expr.clone(), op: None });
                join(n.join_type, &n.left, &n.right, None, keys.collect(), &n.qual)
            }
            _ => Recheck::Kept,
        }
    }

    /// The members of an inheritance tree `children` scan; `None` if that is not what they do.
    fn members(children: &[PlanNode]) -> Option<Recheck> {
        let mut rowid = None;
        let mut members = Vec::with_capacity(children.len());
        for child in children {
            let mut scan = child;
            while let NodeKind::Project(_) | NodeKind::Filter(_) = &scan.kind {
                scan = scan.children().into_iter().next()?;
            }
            let table = match &scan.kind {
                NodeKind::SeqScan(s) => s.table.oid,
                NodeKind::IndexScan(s) => s.table.oid,
                NodeKind::BitmapHeapScan(s) => s.table.oid,
                _ => return None,
            };
            let member = Recheck::of(child);
            let slot = member.rowid_slot()?;
            if *rowid.get_or_insert(slot) != slot {
                return None;
            }
            members.push((table, member));
        }
        Some(Recheck::Members { members, rowid: rowid? })
    }

    /// Whether running the node again reads its output slot `slot` as it was.
    fn tests(&self, slot: usize) -> bool {
        let reads = |e: &BoundExpr| e.any(&mut |x| matches!(&x.kind, ExprKind::InputRef(i) if *i as usize == slot));
        match self {
            Recheck::Scan { quals, rowid } => *rowid == Some(slot) || quals.iter().any(reads),
            Recheck::Members { members, .. } => members.iter().any(|(_, m)| m.tests(slot)),
            Recheck::Filter { input, predicate } => reads(predicate) || input.tests(slot),
            Recheck::Project { input, exprs, from } => {
                exprs.get(slot).is_some_and(Option::is_none)
                    || from.iter().enumerate().any(|(i, place)| {
                        matches!(place, Some(Place::Slot(s) | Place::Identity(s)) if *s == slot) && input.tests(i)
                    })
            }
            Recheck::Join(join) => join.tests(slot, &reads),
            Recheck::Kept => true,
            Recheck::Result { .. } | Recheck::Unknown => false,
        }
    }

    /// Whether running the node again reads the table whose row identity is in output slot `slot`,
    /// and so tests that table's conditions on the row it is given.
    fn reaches(&self, slot: usize) -> bool {
        match self {
            Recheck::Scan { rowid, .. } => *rowid == Some(slot),
            Recheck::Members { rowid, .. } => *rowid == slot,
            Recheck::Filter { input, .. } => input.reaches(slot),
            Recheck::Project { input, from, .. } => from.iter().enumerate().any(|(i, place)| {
                matches!(place, Some(Place::Slot(s) | Place::Identity(s)) if *s == slot) && input.reaches(i)
            }),
            Recheck::Join(join) => match slot.checked_sub(join.outer_width) {
                Some(inner) => join.inner.reaches(inner),
                None => join.outer.reaches(slot),
            },
            Recheck::Result { .. } | Recheck::Kept | Recheck::Unknown => false,
        }
    }

    /// The check for an UPDATE or DELETE whose input `node` joins its target, which has its row identity
    /// in slot `rowid`; `None` when the target's conditions cannot be tested again.
    pub(crate) fn of_join(node: &PlanNode, rowid: usize) -> Option<Recheck> {
        let recheck = Recheck::of(node);
        recheck.reaches(rowid).then_some(recheck)
    }

    /// The output slot of the row identity of a scan under projections.
    fn rowid_slot(&self) -> Option<usize> {
        match self {
            Recheck::Scan { rowid, .. } => *rowid,
            Recheck::Filter { input, .. } => input.rowid_slot(),
            Recheck::Project { input, from, .. } => match from.get(input.rowid_slot()?)? {
                Some(Place::Slot(slot) | Place::Identity(slot)) => Some(*slot),
                None => None,
            },
            _ => None,
        }
    }

    /// Run the node again. `row` is its output row, with the locked versions in place; `None` when it produces none
    /// from them.
    pub(crate) fn run(&self, ex: &mut Executor, row: &[Datum]) -> Result<Option<Row>> {
        match self {
            Recheck::Kept => Ok(Some(row.to_vec())),
            Recheck::Unknown => {
                Err(PgError::new(SqlState::SERIALIZATION_FAILURE, "could not serialize access due to concurrent update"))
            }
            Recheck::Scan { quals, rowid } => {
                if rowid.is_some_and(|slot| row.get(slot).is_none_or(Datum::is_null)) {
                    return Ok(None);
                }
                for qual in quals {
                    if !eval_qual(ex, qual, row)? {
                        return Ok(None);
                    }
                }
                Ok(Some(row.to_vec()))
            }
            Recheck::Members { members, rowid } => {
                let member = match row.get(*rowid) {
                    Some(Datum::Null) | None => return Ok(None),
                    Some(Datum::Record(fields)) => match fields.first() {
                        Some(Datum::Oid(oid)) => members.iter().find(|(table, _)| table == oid),
                        _ => None,
                    },
                    // The table the query names, which comes first.
                    Some(_) => members.first(),
                };
                match member {
                    Some((_, member)) => member.run(ex, row),
                    None => Err(PgError::internal("row of an unknown inheritance member")),
                }
            }
            Recheck::Filter { input, predicate } => {
                let Some(row) = input.run(ex, row)? else { return Ok(None) };
                Ok(eval_qual(ex, predicate, &row)?.then_some(row))
            }
            Recheck::Project { input, exprs, from } => {
                let part = |place: &Option<Place>| match place {
                    Some(Place::Slot(slot)) => row.get(*slot).cloned(),
                    Some(Place::Identity(slot)) => match row.get(*slot) {
                        Some(Datum::Record(fields)) => fields.get(1).cloned(),
                        _ => None,
                    },
                    None => None,
                };
                let below: Row = from.iter().map(|place| part(place).unwrap_or(Datum::Null)).collect();
                let Some(below) = input.run(ex, &below)? else { return Ok(None) };
                let kept = |at: usize| row.get(at).cloned().unwrap_or(Datum::Null);
                let slots = exprs.iter().enumerate();
                slots.map(|(at, e)| e.as_ref().map_or_else(|| Ok(kept(at)), |e| eval(ex, e, &below))).collect::<Result<Row>>().map(Some)
            }
            Recheck::Result { exprs, filter } => {
                if !eval_opt_qual(ex, filter, &[])? {
                    return Ok(None);
                }
                exprs.iter().map(|e| eval(ex, e, &[])).collect::<Result<Row>>().map(Some)
            }
            Recheck::Join(join) => join.run(ex, row),
        }
    }
}

/// Where `exprs`, over a row, have its slot `slot`.
fn place_of(exprs: &[BoundExpr], slot: usize) -> Option<Place> {
    let is_slot = |e: &BoundExpr| matches!(&e.kind, ExprKind::InputRef(i) if *i as usize == slot);
    exprs.iter().enumerate().find_map(|(at, e)| match &e.kind {
        _ if is_slot(e) => Some(Place::Slot(at)),
        ExprKind::Row(r) if matches!(r.args.as_slice(), [_, rowid] if is_slot(rowid)) => Some(Place::Identity(at)),
        _ => None,
    })
}

impl Join {
    /// Whether running the join again reads its output slot `slot` as it was.
    fn tests(&self, slot: usize, reads: &dyn Fn(&BoundExpr) -> bool) -> bool {
        if self.qual.as_ref().is_some_and(reads) {
            return true;
        }
        match slot.checked_sub(self.outer_width) {
            Some(inner) => self.inner.tests(inner) || self.keys.iter().any(|k| k.inner.any(&mut |x| matches!(&x.kind, ExprKind::InputRef(i) if *i as usize == inner))),
            None => {
                self.outer.tests(slot)
                    || self.keys.iter().any(|k| reads(&k.outer))
                    || self.params.iter().flatten().any(reads)
            }
        }
    }

    fn run(&self, ex: &mut Executor, row: &[Datum]) -> Result<Option<Row>> {
        let (left, right) = row
            .split_at_checked(self.outer_width)
            .ok_or_else(|| PgError::internal("join row is narrower than its outer side"))?;
        let outer = self.outer.run(ex, left)?;
        let inner = match (&self.params, &outer) {
            // A side nobody can match is not run: what it reads of the outer row is not there.
            (Some(params), None) if !params.is_empty() => None,
            (Some(params), _) => {
                let outer = outer.as_deref().unwrap_or(left);
                let params = params.iter().map(|p| eval(ex, p, outer)).collect::<Result<Row>>()?;
                ex.with_outer(Rc::new(params), |ex| self.inner.run(ex, right))?
            }
            (None, _) => self.inner.run(ex, right)?,
        };
        // An unlocked side that had no match has no identity to tell so, but only NULLs.
        let inner = inner.filter(|r| !matches!(self.join_type, JoinType::Left | JoinType::Full) || !r.iter().all(Datum::is_null));
        let outer = outer.filter(|r| !matches!(self.join_type, JoinType::Right | JoinType::Full) || !r.iter().all(Datum::is_null));
        let nulls = |n: usize| std::iter::repeat_n(Datum::Null, n);
        if let (Some(outer), Some(inner)) = (&outer, &inner) {
            if self.keys_match(ex, outer, inner)? {
                let joined: Row = outer.iter().chain(inner).cloned().collect();
                if eval_opt_qual(ex, &self.qual, &joined)? {
                    return Ok(Some(joined));
                }
            }
        }
        Ok(match (self.join_type, outer, inner) {
            (JoinType::Left | JoinType::Full, Some(outer), _) => Some(outer.into_iter().chain(nulls(right.len())).collect()),
            (JoinType::Right | JoinType::Full, _, Some(inner)) => Some(nulls(left.len()).chain(inner).collect()),
            _ => None,
        })
    }

    fn keys_match(&self, ex: &mut Executor, outer: &[Datum], inner: &[Datum]) -> Result<bool> {
        for key in &self.keys {
            let (l, r) = (eval(ex, &key.outer, outer)?, eval(ex, &key.inner, inner)?);
            if l.is_null() || r.is_null() {
                return Ok(false);
            }
            let equal = match &key.op {
                Some(op) => {
                    let types = [key.outer.ty, key.inner.ty];
                    crate::eval_call::call_operator(ex, op, &[l, r], &types, TypeId::BOOL)? == Datum::Bool(true)
                }
                None => pgarbor_types::text::collate::with_collation(&ex.se().env, key.outer.collation, |env| {
                    compare::cmp_sort(env, key.outer.ty, &l, &r, false, false)
                })?
                .is_eq(),
            };
            if !equal {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
