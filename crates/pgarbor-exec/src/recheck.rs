//! EvalPlanQual for `LockRows` (PG: `execMain.c` `EvalPlanQualNext`): when a row was locked in a later version than
//! the query read, the plan below runs again with one row from each table: the version just locked, or for a table
//! that is not locked the row the output row was made from.
//!
//! PostgreSQL builds a second executor state for that. Here the output row of the plan holds the whole row of every
//! table it joins (plan.rs: a scan produces all columns, a join both its sides), so [`Recheck`] takes it apart from the
//! top down, tests each scan's and join's conditions on the parts and puts them together again.
//!
//! A semijoin passes on only its outer rows. PostgreSQL carries the inner row that matched along with each of them and
//! tests the new version against that row alone; here [`Lookup`] finds it again, from the outer row as it was read. An
//! antijoin's rows have no inner row, so they pass whatever the new version holds.
use std::cell::RefCell;
use std::rc::Rc;

use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_plan::plan::{JoinType, NodeKind, PlanNode};
use pgarbor_sql::ir::{BoundExpr, ExprKind, OpRef};
use pgarbor_types::{compare, Datum, TypeId};

use pgarbor_types::composite::{Record, Stamp};
use pgarbor_types::context::RowTypeVersion;
use pgarbor_types::{record_version, TypeEnv};

use crate::build::BuildCtx;
use crate::eval::{eval, eval_opt_qual, eval_qual};
use crate::runtime::{Executor, Row, RowSource};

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
    /// Kept rows of functions that return composite types, with the version each type had when the statement began.
    /// PostgreSQL stores the whole-row value it formed then, which the type's definition must still be able to read.
    KeptRows { types: Vec<Oid>, opened: RefCell<Opened> },
    /// Rows of the table are not in the output row, so the plan cannot run again.
    Unknown,
}

/// What held when the statement was opened: the version of each row type, and the table locks taken.
#[derive(Debug, Default)]
pub struct Opened {
    versions: Vec<(Oid, RowTypeVersion)>,
    locks: u64,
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
    /// A hash join, which builds its table of the inner side.
    hashed: bool,
    qual: Option<BoundExpr>,
    /// For a semijoin: how to find the row of the side whose rows go no further.
    lookup: Option<Lookup>,
}

/// The side of a semijoin that only says whether there is a partner, to run again. That is its inner side, or either
/// side of the inner join the planner makes of a semijoin by taking each row of that side once.
struct Lookup {
    /// It is the outer side of the join.
    outer: bool,
    plan: Box<PlanNode>,
    op: RefCell<Option<Box<dyn RowSource>>>,
}

impl std::fmt::Debug for Lookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lookup").field("plan", &self.plan).finish_non_exhaustive()
    }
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
            let lookup = (join_type == JoinType::Semi).then(|| Lookup { outer: false, plan: Box::new(inner.clone()), op: RefCell::new(None) });
            Recheck::Join(Box::new(Join {
                join_type,
                outer: Recheck::of(outer),
                inner: Recheck::of(inner),
                outer_width: outer.width(),
                params,
                keys,
                hashed: matches!(node.kind, NodeKind::HashJoin(_)),
                qual: qual.clone(),
                lookup,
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
                let mut input = Recheck::of(&p.input);
                let from: Vec<Option<Place>> = (0..p.input.width()).map(|slot| place_of(&p.exprs, slot)).collect();
                if let Recheck::Join(join) = &mut input {
                    join.look_up_lost(&p.input, 0, &from);
                }
                let made_anew = matches!(input, Recheck::Result { .. });
                let lost = |slot: usize| !made_anew && from.get(slot).is_none_or(Option::is_none);
                // A condition on a column that did not come up cannot be tested again.
                if matches!(input, Recheck::Kept | Recheck::KeptRows { .. } | Recheck::Unknown) {
                    return input;
                }
                if (0..from.len()).any(|slot| lost(slot) && input.tests(slot)) {
                    return Recheck::Unknown;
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
            NodeKind::FunctionScan(scan) => Recheck::KeptRows {
                types: scan.funcs.iter().map(|f| f.expr.ty.oid).collect(),
                opened: RefCell::default(),
            },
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
            Recheck::Kept | Recheck::KeptRows { .. } => true,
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
            Recheck::Result { .. } | Recheck::Kept | Recheck::KeptRows { .. } | Recheck::Unknown => false,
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
    /// Build the operators that run again. They are no nodes of the statement's plan, so EXPLAIN does not count them.
    pub(crate) fn open(&self, b: &mut BuildCtx) -> Result<()> {
        match self {
            Recheck::Filter { input, .. } | Recheck::Project { input, .. } => input.open(b),
            Recheck::Members { members, .. } => members.iter().try_for_each(|(_, m)| m.open(b)),
            Recheck::Join(join) => {
                if let Some(lookup) = &join.lookup {
                    b.looks_again = true;
                    let (counter, stats) = (b.counter, b.stats.take());
                    let op = b.child(&lookup.plan);
                    (b.counter, b.stats) = (counter, stats);
                    *lookup.op.borrow_mut() = Some(op?);
                }
                join.outer.open(b)?;
                join.inner.open(b)
            }
            Recheck::KeptRows { types, opened } => {
                let env = &b.cx.se.env;
                *opened.borrow_mut() = Opened {
                    versions: types.iter().filter_map(|ty| Some((*ty, env.row_version(*ty, usize::MAX)?))).collect(),
                    locks: b.cx.txn.relation_locks_taken(),
                };
                Ok(())
            }
            Recheck::Scan { .. } | Recheck::Result { .. } | Recheck::Kept | Recheck::Unknown => Ok(()),
        }
    }

    /// The row made again from `row`, which holds the latest versions, where `was` holds those the query read.
    pub(crate) fn run(&self, ex: &mut Executor, row: &[Datum], was: &[Datum]) -> Result<Option<Row>> {
        match self {
            Recheck::Kept => Ok(Some(row.to_vec())),
            Recheck::KeptRows { opened, .. } => {
                let opened = opened.borrow();
                if opened.versions.is_empty() {
                    return Ok(Some(row.to_vec()));
                }
                // PostgreSQL builds the slot's descriptor at the first recheck from what it then knows: the
                // statement's own definitions, and what others committed only if a table lock was taken since,
                // which makes it read their changes.
                let env = if ex.cx.txn.relation_locks_taken() == opened.locks {
                    ex.cx.se.env.clone()
                } else {
                    ex.cx.se.env.with_snapshot(crate::utility::latest_catalog(ex.cx)?)
                };
                let io = ex.cx.se.io_ctx();
                for (ty, was) in &opened.versions {
                    // A value as the statement formed it, to be judged as any stored one is (`heap_datum_check`).
                    let formed = Record::with_stamp(vec![Datum::Null; was.natts], Stamp::new(*ty, was.version));
                    record_version::check_fields(&env, io.config.composite_mismatch, *ty, &formed)?;
                }
                Ok(Some(row.to_vec()))
            }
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
                    Some((_, member)) => member.run(ex, row, was),
                    None => Err(PgError::internal("row of an unknown inheritance member")),
                }
            }
            Recheck::Filter { input, predicate } => {
                let Some(row) = input.run(ex, row, was)? else { return Ok(None) };
                Ok(eval_qual(ex, predicate, &row)?.then_some(row))
            }
            Recheck::Project { input, exprs, from } => {
                let part = |row: &[Datum], place: &Option<Place>| match place {
                    Some(Place::Slot(slot)) => row.get(*slot).cloned(),
                    Some(Place::Identity(slot)) => match row.get(*slot) {
                        Some(Datum::Record(fields)) => fields.get(1).cloned(),
                        _ => None,
                    },
                    None => None,
                };
                let below = |row| from.iter().map(|place| part(row, place).unwrap_or(Datum::Null)).collect::<Row>();
                let Some(below) = input.run(ex, &below(row), &below(was))? else { return Ok(None) };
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
            Recheck::Join(join) => join.run(ex, row, was),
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

/// `node` without the nodes over it that only keep or order its rows.
fn unwrapped(node: &PlanNode) -> &PlanNode {
    match &node.kind {
        NodeKind::Sort(n) => unwrapped(&n.input),
        NodeKind::Materialize(n) => unwrapped(&n.input),
        NodeKind::Memoize(n) => unwrapped(&n.input),
        _ => node,
    }
}

/// Whether no two rows of `node` are the same.
fn distinct(node: &PlanNode) -> bool {
    match &node.kind {
        NodeKind::Aggregate(n) => n.aggs.is_empty() && !n.group_keys.is_empty(),
        NodeKind::Distinct(_) => true,
        NodeKind::Project(n) => distinct(&n.input),
        NodeKind::Sort(n) => distinct(&n.input),
        NodeKind::Materialize(n) => distinct(&n.input),
        NodeKind::Memoize(n) => distinct(&n.input),
        _ => false,
    }
}

/// Whether a join node guarantees at most one inner row per outer row.
fn is_inner_unique(node: &PlanNode) -> bool {
    match &unwrapped(node).kind {
        NodeKind::NestedLoop(n) => n.inner_unique,
        NodeKind::HashJoin(n) => n.inner_unique,
        NodeKind::MergeJoin(n) => n.inner_unique,
        _ => false,
    }
}

impl Join {
    /// Whether running the join again reads its output slot `slot` as it was.
    /// A side that was made to hold each row once (or proven `inner_unique` by the planner), and
    /// whose columns the rows above do not keep, is found again as the inner side of a semijoin is.
    fn look_up_lost(&mut self, node: &PlanNode, start: usize, from: &[Option<Place>]) {
        let (outer, inner) = match (&unwrapped(node).kind, unwrapped(node).children().as_slice()) {
            (NodeKind::NestedLoop(_) | NodeKind::HashJoin(_) | NodeKind::MergeJoin(_), [outer, inner]) => (*outer, *inner),
            _ => return,
        };
        let middle = start + self.outer_width;
        if let Recheck::Join(join) = &mut self.outer {
            join.look_up_lost(outer, start, from);
        }
        if let Recheck::Join(join) = &mut self.inner {
            join.look_up_lost(inner, middle, from);
        }
        if self.join_type != JoinType::Inner {
            return;
        }
        let lost = |mut slots: std::ops::Range<usize>| slots.all(|slot| from.get(slot).is_none_or(Option::is_none));
        let (side, flipped) = if (distinct(inner) || is_inner_unique(node)) && lost(middle..middle + inner.width()) {
            (inner, false)
        } else if distinct(outer) && lost(start..middle) {
            (outer, true)
        } else {
            return;
        };
        self.lookup = Some(Lookup { outer: flipped, plan: Box::new(side.clone()), op: RefCell::new(None) });
    }

    /// Whether `slot` of the join's rows is one that [`Join::find`] fills in.
    fn found_anew(&self, slot: usize) -> bool {
        let (side, at) = match slot.checked_sub(self.outer_width) {
            Some(at) => (&self.inner, at),
            None => (&self.outer, slot),
        };
        self.lookup.as_ref().is_some_and(|l| l.outer == (slot < self.outer_width))
            || matches!(side, Recheck::Join(join) if join.found_anew(at))
    }

    fn tests(&self, slot: usize, reads: &dyn Fn(&BoundExpr) -> bool) -> bool {
        if self.found_anew(slot) {
            return false;
        }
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

    fn run(&self, ex: &mut Executor, row: &[Datum], was: &[Datum]) -> Result<Option<Row>> {
        if self.join_type == JoinType::Anti {
            return self.outer.run(ex, row, was);
        }
        if let Some(lookup) = &self.lookup {
            return self.run_half(ex, lookup, row, was);
        }
        let (was_left, was_right) = was
            .split_at_checked(self.outer_width)
            .ok_or_else(|| PgError::internal("join row is narrower than its outer side"))?;
        let (left, right) = row
            .split_at_checked(self.outer_width)
            .ok_or_else(|| PgError::internal("join row is narrower than its outer side"))?;
        let outer = self.outer.run(ex, left, was_left)?;
        let inner = match (&self.params, &outer) {
            // A side nobody can match is not run: what it reads of the outer row is not there.
            (Some(params), None) if !params.is_empty() => None,
            (Some(params), _) => {
                let outer = outer.as_deref().unwrap_or(left);
                let params = params.iter().map(|p| eval(ex, p, outer)).collect::<Result<Row>>()?;
                ex.with_outer(Rc::new(params), |ex| self.inner.run(ex, right, was_right))?
            }
            (None, _) => self.inner.run(ex, right, was_right)?,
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

    /// A semijoin, one side of which is run again to find the partner the row had. The new version of the other side
    /// is tested against that partner alone.
    fn run_half(&self, ex: &mut Executor, lookup: &Lookup, row: &[Datum], was: &[Datum]) -> Result<Option<Row>> {
        // A semijoin's rows are those of its outer side; an inner join's hold both.
        let at = if self.join_type == JoinType::Semi { 0 } else { self.outer_width };
        let short = || PgError::internal("join row is narrower than its outer side");
        let (kept, was_kept) = match lookup.outer {
            true => (row.get(at..).ok_or_else(short)?, was.get(at..).ok_or_else(short)?),
            false if self.join_type == JoinType::Semi => (row, was),
            false => (row.get(..at).ok_or_else(short)?, was.get(..at).ok_or_else(short)?),
        };
        let Some(partner) = self.find(ex, lookup, was_kept)? else { return Ok(None) };
        let (outer, inner) = if lookup.outer {
            let inner = self.inner_beside(ex, &partner, kept, was_kept)?;
            (Some(partner), inner)
        } else {
            let Some(outer) = self.outer.run(ex, kept, was_kept)? else { return Ok(None) };
            // `partner` was just returned fresh from `lookup.plan` (which already evaluated its own quals).
            // When `inner` has no outer params and its projected `Recheck` dropped a tested column (`Unknown`),
            // keep `partner` instead of aborting with 40001; `self.joins(ex, &outer, &inner)` still re-checks
            // the join condition against the new `outer` row.
            let inner = if self.params.is_none() && matches!(self.inner, Recheck::Unknown) {
                Some(partner)
            } else {
                self.inner_beside(ex, &outer, &partner, &partner)?
            };
            (Some(outer), inner)
        };
        let (Some(outer), Some(inner)) = (outer, inner) else { return Ok(None) };
        if !self.joins(ex, &outer, &inner)? {
            return Ok(None);
        }
        Ok(Some(match self.join_type {
            JoinType::Semi => outer,
            _ => outer.into_iter().chain(inner).collect(),
        }))
    }

    /// The inner side run again with what it reads of `outer`.
    fn inner_beside(&self, ex: &mut Executor, outer: &[Datum], row: &[Datum], was: &[Datum]) -> Result<Option<Row>> {
        match &self.params {
            Some(params) => {
                let params = params.iter().map(|p| eval(ex, p, outer)).collect::<Result<Row>>()?;
                ex.with_outer(Rc::new(params), |ex| self.inner.run(ex, row, was))
            }
            None => self.inner.run(ex, row, was),
        }
    }

    /// The row of the side that is looked up which joins `kept`, the row of the other side as it was read: the
    /// first one, but the last for a hashed inner side, whose chains PostgreSQL reads newest first.
    fn find(&self, ex: &mut Executor, lookup: &Lookup, kept: &[Datum]) -> Result<Option<Row>> {
        let params = match &self.params {
            Some(params) if !lookup.outer => params.iter().map(|p| eval(ex, p, kept)).collect::<Result<Row>>()?,
            _ => Vec::new(),
        };
        let mut slot = lookup.op.borrow_mut();
        let Some(op) = slot.as_mut() else { return Err(PgError::internal("inner plan of a semijoin was not built")) };
        let newest = self.hashed && !lookup.outer;
        let mut search = |ex: &mut Executor| {
            let mut partner = None;
            op.rescan(ex, &params)?;
            while let Some(found) = op.next(ex)? {
                let joins = if lookup.outer {
                    match self.inner_beside(ex, &found, kept, kept)? {
                        Some(inner) => self.joins(ex, &found, &inner)?,
                        None => false,
                    }
                } else {
                    self.joins(ex, kept, &found)?
                };
                if joins {
                    partner = Some(found);
                    if !newest {
                        break;
                    }
                }
            }
            Ok(partner)
        };
        match &self.params {
            Some(_) if !lookup.outer => ex.with_outer(Rc::new(params.clone()), search),
            _ => search(ex),
        }
    }

    fn joins(&self, ex: &mut Executor, outer: &[Datum], inner: &[Datum]) -> Result<bool> {
        if !self.keys_match(ex, outer, inner)? {
            return Ok(false);
        }
        let joined: Row = outer.iter().chain(inner).cloned().collect();
        eval_opt_qual(ex, &self.qual, &joined)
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

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_plan::plan::{HashJoinNode, OutCol, ProjectNode, SeqScan, TableRef};

    fn scan_node(name: &str, oid: Oid, with_rowid: bool) -> PlanNode {
        let mut out = vec![OutCol { name: "a".to_string(), ty: TypeId::INT4 }];
        if with_rowid {
            out.push(OutCol { name: "ctid".to_string(), ty: TypeId::TID });
        }
        PlanNode {
            kind: NodeKind::SeqScan(SeqScan {
                table: TableRef {
                    check_as: None,
                    select_cols: Vec::new(),
                    select_acl: None,
                    oid,
                    schema: "public".to_string(),
                    name: name.to_string(),
                    alias: name.to_string(),
                    ncols: 1,
                    col_types: vec![TypeId::INT4],
                },
                filter: None,
                with_rowid,
                system: Vec::new(),
                needed: vec![true],
                sample: None,
                tid: None,
            }),
            out,
            est: Default::default(),
            vars: Vec::new(),
            ordering: Vec::new(),
            props: Vec::new(), hints: Default::default(),
            level: 0,
        }
    }

    #[test]
    fn hash_join_inner_unique_uses_lookup_for_lost_inner_side() {
        let outer = scan_node("t", 16400, true);
        let inner = scan_node("s", 16401, false);
        let eq = pgarbor_sql::ir::OpRef {
            op: 96,
            proc: 65,
            name: "=".to_string(),
            volatility: pgarbor_types::catalog_data::Volatility::Immutable,
            strict: true,
            collation: 0,
        };
        let mk_join = |inner_unique: bool| PlanNode {
            kind: NodeKind::HashJoin(Box::new(HashJoinNode {
                join_type: JoinType::Inner,
                inner_unique,
                outer: outer.clone(),
                inner: inner.clone(),
                outer_keys: vec![BoundExpr::input_ref(0, TypeId::INT4)],
                inner_keys: vec![BoundExpr::input_ref(0, TypeId::INT4)],
                eq_ops: vec![eq.clone()],
                qual: None,
                parallel: false,
            })),
            out: vec![
                OutCol { name: "a".to_string(), ty: TypeId::INT4 },
                OutCol { name: "ctid".to_string(), ty: TypeId::TID },
                OutCol { name: "a".to_string(), ty: TypeId::INT4 },
            ],
            est: Default::default(),
            vars: Vec::new(),
            ordering: Vec::new(),
            props: Vec::new(), hints: Default::default(),
            level: 0,
        };
        let wrap = |input: PlanNode| PlanNode {
            kind: NodeKind::Project(Box::new(ProjectNode::new(
                input,
                vec![BoundExpr::input_ref(0, TypeId::INT4), BoundExpr::input_ref(1, TypeId::TID)],
            ))),
            out: vec![
                OutCol { name: "a".to_string(), ty: TypeId::INT4 },
                OutCol { name: "ctid".to_string(), ty: TypeId::TID },
            ],
            est: Default::default(),
            vars: Vec::new(),
            ordering: Vec::new(),
            props: Vec::new(), hints: Default::default(),
            level: 0,
        };

        let unique_recheck = Recheck::of_join(&wrap(mk_join(true)), 1);
        assert!(matches!(
            unique_recheck,
            Some(Recheck::Project { ref input, .. })
                if matches!(input.as_ref(), Recheck::Join(j) if j.lookup.as_ref().is_some_and(|l| !l.outer))
        ));

        // Without `inner_unique`, a lost non-distinct inner side cannot be looked up safely.
        assert!(Recheck::of_join(&wrap(mk_join(false)), 1).is_none());
    }

    #[test]
    fn project_dropping_tested_qual_column_returns_unknown() {
        let mut scan = scan_node("t", 16400, true);
        if let NodeKind::SeqScan(ref mut s) = scan.kind {
            s.filter = Some(BoundExpr::input_ref(0, TypeId::INT4));
        }
        let project = PlanNode {
            kind: NodeKind::Project(Box::new(ProjectNode::new(
                scan,
                vec![BoundExpr::input_ref(1, TypeId::TID)],
            ))),
            out: vec![OutCol { name: "ctid".to_string(), ty: TypeId::TID }],
            est: Default::default(),
            vars: Vec::new(),
            ordering: Vec::new(),
            props: Vec::new(), hints: Default::default(),
            level: 0,
        };
        assert!(matches!(Recheck::of(&project), Recheck::Unknown));

        // An outer Project must preserve Recheck::Unknown rather than downgrading it to Kept.
        let outer = PlanNode {
            kind: NodeKind::Project(Box::new(ProjectNode::new(
                project,
                vec![BoundExpr::input_ref(0, TypeId::TID)],
            ))),
            out: vec![OutCol { name: "ctid".to_string(), ty: TypeId::TID }],
            est: Default::default(),
            vars: Vec::new(),
            ordering: Vec::new(),
            props: Vec::new(), hints: Default::default(),
            level: 0,
        };
        assert!(matches!(Recheck::of(&outer), Recheck::Unknown));
    }
}
