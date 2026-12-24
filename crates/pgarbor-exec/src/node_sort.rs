//! `Sort` and `Limit` operators (lease EXE-23, north-star). PG: `nodeSort.c`, `nodeLimit.c`.
//!
//! ## Sort
//! Blocking: on the first `next` drain the input, then emit in key order. Keys = `SortKeyRt::from_spec`
//! of `keys` (evaluated ONCE per row), compared with `sortutil::compare_keys`; `sortutil::sort_rows` for
//! the full sort. With `limit: Some(n)` (top-N: offset already added) keep only the best `n` rows with
//! `sortutil::TopN`. Output row = input row. `rescan(params)`: if `ex.epoch()` is unchanged since the
//! sort was done and the input is parameter-independent re-emit from the start without re-reading;
//! otherwise rescan the input and sort again.
//!
//! ## Limit
//! `count`/`offset` expressions are evaluated ONCE per scan over the empty row (`Param`/`Const`/stable):
//! `count` NULL = no limit; `offset` NULL = 0; negative `count` -> `error::limit_negative()` (2201W),
//! negative `offset` -> `error::offset_negative()` (2201X) (checked when the scan starts, before the
//! first row). Skip `offset` rows, then emit up to `count` rows. `count == 0` must NOT pull any input
//! row. `with_ties`: after `count` rows continue emitting while the next input row's `ties_keys` values
//! are equal (`compare_keys` == Equal) to the LAST emitted row's (input is sorted by them); `count == 0`
//! with ties emits nothing. Output row = input row. Int8 limit values (`Datum::Int8`).
use std::cmp::Ordering;

use pgarbor_common::{Oid, PgError, Result};
use pgarbor_plan::explain_fmt::{ScanCounters, SortReport};
use pgarbor_plan::plan::{LimitNode, PlanNode, SortNode};
use pgarbor_sql::ir::BoundExpr;
use pgarbor_types::{Datum, TypeId};

use crate::build::BuildCtx;
use crate::error;
use crate::eval::eval;
use crate::node_window::same_keys;
use pgarbor_types::context::TypeEnv;
use crate::runtime::{Executor, Row, RowPosition, RowSource, Walk};
use crate::sort_space::SortSpace;
use crate::sortutil::{compare_keys, eval_keys, sort_rows, SortKeyRt, TopN};

/// Sort operator state (module docs).
struct SortOp {
    /// The locks of each input row, when the input locks rows. Buffered rows then end in a slot with
    /// their index here.
    locks: Vec<Vec<RowPosition>>,
    /// The locks of the row returned last.
    current: Option<Vec<RowPosition>>,
    input: Box<dyn RowSource>,
    keys: Vec<SortKeyRt>,
    /// Top-N bound (`SortNode::limit`), converted to `usize`.
    limit: Option<usize>,
    /// Sorted output of the current pass; valid when `filled`.
    rows: Vec<Row>,
    /// Which of them was returned last.
    walk: Walk,
    filled: bool,
    /// Epoch observed when `rows` was built.
    filled_epoch: u64,
    /// Whether the pass that built `rows` had no parameters.
    filled_no_params: bool,
    /// Whether the current pass has no parameters (set by `rescan`; true before the first rescan).
    cur_no_params: bool,
    ticks: u32,
    /// With statistics: the types of a row, and whether the parent reads the result more than once.
    measured: Option<(Vec<TypeId>, bool)>,
    report: Option<SortReport>,
}

impl SortOp {
    fn input_locks(&self) -> Vec<RowPosition> {
        let mut all = Vec::new();
        self.input.positions(&mut all);
        all.retain(|p| p.locked);
        all
    }

    /// Note which rows an input row locked.
    fn note_locks(&mut self, locking: bool, row: &mut Row) {
        if locking {
            row.push(Datum::Int8(self.locks.len() as i64));
            self.locks.push(self.input_locks());
        }
    }

    /// Count a row in `space`, which is given up where the size of a row is not known.
    fn measure(&self, ex: &mut Executor, space: &mut Option<SortSpace>, keys: &[Datum], row: &[Datum]) -> Result<()> {
        if let Some(counted) = space {
            if !counted.add(ex, &self.keys, keys, row)? {
                *space = None;
            }
        }
        Ok(())
    }

    /// Drain the input and sort it into `rows`.
    fn fill(&mut self, ex: &mut Executor) -> Result<()> {
        let limit = self.limit;
        let locking = !self.input_locks().is_empty();
        self.locks.clear();
        let mut space = self
            .measured
            .as_ref()
            .map(|(types, rewinds)| SortSpace::new(ex.cx, types.clone(), limit.map(|n| n as u64), *rewinds));
        let rows: Vec<Row> = match limit {
            None => {
                let mut all: Vec<Row> = Vec::new();
                while let Some(mut row) = self.input.next(ex)? {
                    ex.tick(&mut self.ticks)?;
                    self.measure(ex, &mut space, &[], &row)?;
                    self.note_locks(locking, &mut row);
                    all.push(row);
                }
                sort_rows(ex, &self.keys, &mut all)?;
                all
            }
            Some(n) => {
                let mut top = TopN::new(n);
                while let Some(mut row) = self.input.next(ex)? {
                    ex.tick(&mut self.ticks)?;
                    let kv = eval_keys(ex, &self.keys, &row)?;
                    self.measure(ex, &mut space, &kv, &row)?;
                    self.note_locks(locking, &mut row);
                    top.push(ex, &self.keys, kv, row)?;
                }
                top.into_sorted(ex, &self.keys)?
            }
        };
        self.report = space.map(SortSpace::finish);
        self.rows = rows;
        self.walk = Walk::default();
        self.filled = true;
        self.filled_epoch = ex.epoch();
        self.filled_no_params = self.cur_no_params;
        Ok(())
    }
}

impl RowSource for SortOp {
    /// Locked rows alone: PG locks above a sort, while a scan below one is out of a cursor's reach.
    fn positions(&self, out: &mut Vec<RowPosition>) {
        match &self.current {
            Some(locks) => out.extend(locks),
            None => out.extend(self.input_locks().into_iter().map(|p| RowPosition { rowid: None, ..p })),
        }
    }

    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if !self.filled {
            self.fill(ex)?;
        }
        let Some(at) = self.walk.next(self.rows.len()) else {
            self.walk.end(self.rows.len());
            self.current = None;
            return Ok(None);
        };
        // Clone instead of taking: a rescan may re-emit the buffered rows.
        let mut row = self.rows[at].clone();
        if !self.locks.is_empty() {
            let noted = match row.pop() {
                Some(Datum::Int8(i)) => self.locks.get(i as usize).cloned(),
                _ => None,
            };
            self.current = Some(noted.ok_or_else(|| PgError::internal("sorted row lost its row locks"))?);
        }
        Ok(Some(row))
    }

    /// But for row locks, which no cursor takes that goes back.
    fn read_both_ways(&mut self) -> bool {
        self.input_locks().is_empty()
    }

    fn prev(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
        Ok(self.walk.prev().map(|at| self.rows[at].clone()))
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        let no_params = params.is_empty();
        let reuse = self.filled && self.filled_no_params && no_params && self.filled_epoch == ex.epoch();
        self.cur_no_params = no_params;
        self.walk = Walk::default();
        self.current = None;
        if reuse {
            return Ok(());
        }
        self.input.rescan(ex, params)?;
        self.rows.clear();
        self.filled = false;
        Ok(())
    }

    fn set_tuple_bound(&mut self, ex: &mut Executor, bound: Option<u64>) -> Result<()> {
        let bound = bound.map(|b| usize::try_from(b).unwrap_or(usize::MAX));
        // Rows kept from the last pass do for the same bound only, or a smaller one.
        let too_few = match (self.limit, bound) {
            (None, _) => false,
            (Some(kept), Some(needed)) => needed > kept,
            (Some(_), None) => true,
        };
        if self.filled && too_few {
            self.input.rescan(ex, &[])?;
            self.rows.clear();
            self.walk = Walk::default();
            self.filled = false;
        }
        self.limit = bound;
        Ok(())
    }

    fn scan_counters(&self) -> ScanCounters {
        ScanCounters { sort: self.report, ..ScanCounters::default() }
    }
}

pub fn build_sort(node: &PlanNode, n: &SortNode, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let measured = b.stats.is_some().then(|| (node.out_types(), b.take_rewinds()));
    let input = b.child(&n.input)?;
    let limit = match n.limit {
        Some(l) => Some(usize::try_from(l).unwrap_or(usize::MAX)),
        None => None,
    };
    let keys: Vec<SortKeyRt> = n.keys.iter().map(SortKeyRt::from_spec).collect();
    let (input, presorted): (Box<dyn RowSource>, bool) = match n.keys.get(..n.presorted).filter(|k| !k.is_empty()) {
        Some(prefix) => {
            let groups = Groups {
                types: prefix.iter().map(|k| (k.expr.ty, k.expr.collation)).collect(),
                keys: prefix.iter().map(SortKeyRt::from_spec).collect(),
                input,
                current: None,
                ahead: None,
                done: false,
            };
            (Box::new(groups), true)
        }
        None => (input, false),
    };
    let sort = SortOp {
        locks: Vec::new(),
        current: None,
        input,
        keys,
        limit,
        rows: Vec::new(),
        walk: Walk::default(),
        filled: false,
        filled_epoch: 0,
        filled_no_params: true,
        cur_no_params: true,
        ticks: 0,
        measured,
        report: None,
    };
    Ok(if presorted { Box::new(IncrementalSortOp(sort)) } else { Box::new(sort) })
}

/// One group after another of an input that is sorted by `keys` already: the rows of a group, then `None`.
struct Groups {
    input: Box<dyn RowSource>,
    keys: Vec<SortKeyRt>,
    types: Vec<(TypeId, Oid)>,
    /// The keys of the group being read.
    current: Option<Vec<Datum>>,
    /// The first row of the next group.
    ahead: Option<(Row, Vec<Datum>)>,
    done: bool,
}

impl RowSource for Groups {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if let Some((row, key)) = self.ahead.take() {
            self.current = Some(key);
            return Ok(Some(row));
        }
        if self.done {
            return Ok(None);
        }
        let Some(row) = self.input.next(ex)? else {
            self.done = true;
            return Ok(None);
        };
        let key = eval_keys(ex, &self.keys, &row)?;
        if let Some(current) = &self.current {
            let env: &dyn TypeEnv = &ex.se().env;
            if !same_keys(env, &self.types, current, &key)? {
                self.current = None;
                self.ahead = Some((row, key));
                return Ok(None);
            }
        } else {
            self.current = Some(key);
        }
        Ok(Some(row))
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        (self.current, self.ahead, self.done) = (None, None, false);
        self.input.rescan(ex, params)
    }
}

/// PG's Incremental Sort: a `SortOp` over one group of `Groups` at a time, so that only a group is held
/// and nothing past the last group that is wanted is read.
struct IncrementalSortOp(SortOp);

impl IncrementalSortOp {
    fn restart(&mut self) {
        self.0.rows.clear();
        self.0.walk = Walk::default();
        self.0.filled = false;
    }
}

impl RowSource for IncrementalSortOp {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        loop {
            if let Some(row) = self.0.next(ex)? {
                return Ok(Some(row));
            }
            // Only the pass after the last group finds no row.
            if self.0.rows.is_empty() {
                return Ok(None);
            }
            self.restart();
        }
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        self.restart();
        self.0.input.rescan(ex, params)
    }
}

/// Why a limit gives no more rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Over {
    #[default]
    No,
    /// It never gave one (PG `LIMIT_EMPTY`).
    Empty,
    /// The input has ended, with a row after the last tie read or not.
    Input,
    Ties,
    /// All that were wanted.
    Count,
}

/// What a limit keeps to be read backwards.
#[derive(Default)]
struct LastRow {
    row: Option<Row>,
    /// The reader has gone back from the first row: the input still stands on it (PG `LIMIT_WINDOWSTART`).
    before: bool,
}

/// Limit operator state (module docs).
struct LimitOp {
    input: Box<dyn RowSource>,
    count: Option<BoundExpr>,
    offset: Option<BoundExpr>,
    with_ties: bool,
    ties_keys: Vec<SortKeyRt>,
    /// The scan has evaluated its bounds (reset by `rescan`).
    started: bool,
    /// Whether the scan is over; further calls return `None` without pulling input.
    over: Over,
    last: Option<LastRow>,
    /// Effective row limit of this scan; `None` = no limit.
    limit: Option<u64>,
    /// Input rows still to discard for OFFSET.
    to_skip: u64,
    /// Rows emitted by this scan so far.
    emitted: u64,
    /// Tie keys of the last row counted by LIMIT (WITH TIES).
    last_keys: Vec<Datum>,
    ticks: u32,
}

/// Integer value of a LIMIT/OFFSET result.
fn int8_value(d: &Datum) -> Result<i64> {
    match d {
        Datum::Int8(v) => Ok(*v),
        Datum::Int4(v) => Ok(i64::from(*v)),
        Datum::Int2(v) => Ok(i64::from(*v)),
        _ => Err(PgError::internal("LIMIT/OFFSET value is not an integer")),
    }
}

impl LimitOp {
    /// Evaluate OFFSET and LIMIT for this scan (offset first, as PostgreSQL does).
    fn start(&mut self, ex: &mut Executor) -> Result<()> {
        let offset_value = match &self.offset {
            Some(e) => eval(ex, e, &[])?,
            None => Datum::Null,
        };
        let skip: u64 = match offset_value {
            Datum::Null => 0,
            d => {
                let v = int8_value(&d)?;
                if v < 0 {
                    return Err(error::offset_negative());
                }
                v as u64
            }
        };
        let count_value = match &self.count {
            Some(e) => eval(ex, e, &[])?,
            None => Datum::Null,
        };
        let limit: Option<u64> = match count_value {
            Datum::Null => None,
            d => {
                let v = int8_value(&d)?;
                if v < 0 {
                    return Err(error::limit_negative());
                }
                Some(v as u64)
            }
        };
        self.to_skip = skip;
        self.limit = limit;
        self.started = true;
        // PG `compute_tuples_needed`: ties need rows after the last one counted.
        let needed = limit.filter(|_| !self.with_ties).map(|n| n.saturating_add(skip));
        self.input.set_tuple_bound(ex, needed)
    }

    fn advance(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if self.over != Over::No {
            return Ok(None);
        }
        if !self.started {
            self.start(ex)?;
        }
        // LIMIT 0 (with or without ties) emits nothing and must not touch the input.
        if self.limit == Some(0) {
            self.over = Over::Empty;
            return Ok(None);
        }
        while self.to_skip > 0 {
            ex.tick(&mut self.ticks)?;
            match self.input.next(ex)? {
                Some(_) => self.to_skip -= 1,
                None => {
                    self.over = Over::Empty;
                    return Ok(None);
                }
            }
        }
        let reached = match self.limit {
            Some(n) => self.emitted >= n,
            None => false,
        };
        if !reached {
            return match self.input.next(ex)? {
                Some(row) => {
                    self.emitted += 1;
                    if self.with_ties && self.limit == Some(self.emitted) {
                        self.last_keys = eval_keys(ex, &self.ties_keys, &row)?;
                    }
                    Ok(Some(row))
                }
                None => {
                    self.over = if self.emitted == 0 { Over::Empty } else { Over::Input };
                    Ok(None)
                }
            };
        }
        // The count is reached: only WITH TIES continues, while rows tie with the last counted row.
        if !self.with_ties {
            self.over = Over::Count;
            return Ok(None);
        }
        match self.input.next(ex)? {
            None => {
                self.over = Over::Input;
                Ok(None)
            }
            Some(row) => {
                let keys = eval_keys(ex, &self.ties_keys, &row)?;
                if compare_keys(ex, &self.ties_keys, &self.last_keys, &keys)? == Ordering::Equal {
                    self.emitted += 1;
                    Ok(Some(row))
                } else {
                    self.over = Over::Ties;
                    Ok(None)
                }
            }
        }
    }
}

impl RowSource for LimitOp {
    fn positions(&self, out: &mut Vec<RowPosition>) {
        self.input.positions(out);
    }

    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if let Some(last) = self.last.as_mut().filter(|l| l.before) {
            last.before = false;
            return Ok(last.row.clone());
        }
        let row = self.advance(ex)?;
        if let (Some(last), Some(row)) = (&mut self.last, &row) {
            last.row = Some(row.clone());
        }
        Ok(row)
    }

    fn read_both_ways(&mut self) -> bool {
        self.last = Some(LastRow::default());
        self.input.read_both_ways()
    }

    /// PG `ExecLimit`, which returns the last row as it is after the end of the window.
    fn prev(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        let last = self.last.as_mut().ok_or_else(|| PgError::internal("a limit was not asked to go back"))?;
        match self.over {
            Over::Empty => return Ok(None),
            Over::Count => {
                self.over = Over::No;
                return Ok(last.row.clone());
            }
            // The input stands after the row returned last.
            Over::Input | Over::Ties => self.over = Over::No,
            Over::No if self.emitted <= 1 => {
                last.before = self.emitted == 1;
                return Ok(None);
            }
            Over::No => self.emitted -= 1,
        }
        let row = self.input.prev(ex)?.ok_or_else(|| PgError::internal("LIMIT subplan failed to run backwards"))?;
        last.row = Some(row.clone());
        Ok(Some(row))
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        self.started = false;
        self.over = Over::No;
        self.last = self.last.take().map(|_| LastRow::default());
        self.limit = None;
        self.to_skip = 0;
        self.emitted = 0;
        self.last_keys.clear();
        self.input.rescan(ex, params)
    }
}

pub fn build_limit(node: &PlanNode, n: &LimitNode, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let _ = node;
    let input = b.child(&n.input)?;
    Ok(Box::new(LimitOp {
        input,
        count: n.count.clone(),
        offset: n.offset.clone(),
        with_ties: n.with_ties,
        ties_keys: n.ties_keys.iter().map(SortKeyRt::from_spec).collect(),
        started: false,
        over: Over::No,
        last: None,
        limit: None,
        to_skip: 0,
        emitted: 0,
        last_keys: Vec::new(),
        ticks: 0,
    }))
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::VecDeque;

    use pgarbor_sql::ir::{ExprKind, BoundExpr};
    use pgarbor_types::context::IoConfig;
    use pgarbor_types::TypeId;

    use super::*;
    use crate::context::{ExecContext, SessionEnv};
    use crate::memtxn::MemTxn;
    use crate::runtime::Runtime;
    use crate::{NoGuc, NoServices};

    /// Input operator that yields preset rows and counts how many were pulled.
    struct VecSource {
        rows: VecDeque<Row>,
        pulls: std::rc::Rc<Cell<u32>>,
    }

    impl RowSource for VecSource {
        fn next(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
            self.pulls.set(self.pulls.get() + 1);
            Ok(self.rows.pop_front())
        }
        fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
            Ok(())
        }
    }

    fn row(v: i64) -> Row {
        vec![Datum::Int8(v)]
    }

    fn int8_const(v: i64) -> BoundExpr {
        BoundExpr { kind: ExprKind::Const(Datum::Int8(v)), ty: TypeId::INT8, collation: 0 }
    }

    fn with_executor<T>(f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let guc = NoGuc;
        let services = NoServices;
        let rng = Cell::new(1u128);
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut txn = MemTxn::new();
        let mut cx = ExecContext::new(&mut txn, se);
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);
        f(&mut ex)
    }

    fn limit_op(input: Box<dyn RowSource>, count: Option<BoundExpr>, offset: Option<BoundExpr>) -> LimitOp {
        LimitOp {
            input,
            count,
            offset,
            with_ties: false,
            ties_keys: Vec::new(),
            started: false,
            over: Over::No,
            last: None,
            limit: None,
            to_skip: 0,
            emitted: 0,
            last_keys: Vec::new(),
            ticks: 0,
        }
    }

    fn drain(op: &mut dyn RowSource, ex: &mut Executor) -> Result<Vec<Row>> {
        let mut out = Vec::new();
        while let Some(r) = op.next(ex)? {
            out.push(r);
        }
        Ok(out)
    }

    #[test]
    fn limit_without_bounds_passes_rows_through() {
        let pulls = std::rc::Rc::new(Cell::new(0));
        let src = VecSource { rows: VecDeque::from(vec![row(1), row(2)]), pulls: pulls.clone() };
        let out = with_executor(|ex| {
            let mut op = limit_op(Box::new(src), None, None);
            drain(&mut op, ex)
        });
        assert_eq!(out.ok().expect("limit without bounds"), vec![row(1), row(2)]);
        assert_eq!(pulls.get(), 3);
    }

    #[test]
    fn limit_zero_pulls_no_input_row() {
        let pulls = std::rc::Rc::new(Cell::new(0));
        let src = VecSource { rows: VecDeque::from(vec![row(1), row(2)]), pulls: pulls.clone() };
        let out = with_executor(|ex| {
            let mut op = limit_op(Box::new(src), Some(int8_const(0)), None);
            drain(&mut op, ex)
        });
        assert!(out.ok().expect("limit 0").is_empty());
        assert_eq!(pulls.get(), 0);
    }

    #[test]
    fn negative_limit_is_2201w() {
        let src = VecSource { rows: VecDeque::from(vec![row(1)]), pulls: std::rc::Rc::new(Cell::new(0)) };
        let err = with_executor(|ex| {
            let mut op = limit_op(Box::new(src), Some(int8_const(-1)), None);
            drain(&mut op, ex)
        });
        assert!(err.is_err());
    }

    #[test]
    fn offset_skips_rows_then_limits() {
        let src = VecSource {
            rows: VecDeque::from(vec![row(1), row(2), row(3), row(4)]),
            pulls: std::rc::Rc::new(Cell::new(0)),
        };
        let out = with_executor(|ex| {
            let mut op = limit_op(Box::new(src), Some(int8_const(2)), Some(int8_const(1)));
            drain(&mut op, ex)
        });
        assert_eq!(out.ok().expect("offset"), vec![row(2), row(3)]);
    }
}
