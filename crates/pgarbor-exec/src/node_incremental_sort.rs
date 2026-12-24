//! `Sort` of rows that have the order of the first `presorted` keys already (`Incremental Sort`). PG:
//! `nodeIncrementalSort.c`.
//!
//! Rows that are equal on the presorted keys form a group, and the groups follow each other in the right order. A sort for
//! every group would be slow where they are small, so there are two ways to read, as in PostgreSQL:
//!
//! * a *full sort*: at least [`LEAST`] rows, then the rest of the group of the last of them, sorted by all keys;
//! * a *prefix sort*: once a full sort has more than [`MOST`] rows its last group is probably a large one. The rows it has
//!   are handed out group by group, and the last group is completed from the input and sorted by itself.
//!
//! No more than a batch is in memory, and with a bound ([`RowSource::set_tuple_bound`]) no more input is read than the first
//! rows need. Nothing is kept for another pass: `rescan` starts over.
use std::cmp::Ordering;
use std::collections::VecDeque;

use pgarbor_common::Result;
use pgarbor_plan::explain_fmt::{GroupsReport, IncrementalReport, ScanCounters};
use pgarbor_plan::plan::{PlanNode, SortNode};
use pgarbor_types::{Datum, TypeId};

use crate::build::BuildCtx;
use crate::runtime::{Executor, Row, RowPosition, RowSource};
use crate::sort_space::SortSpace;
use crate::sortutil::{compare_keys, eval_keys, sort_rows, SortKeyRt, TopN};

/// Rows of a full sort before it looks for the end of a group (PG `DEFAULT_MIN_GROUP_SIZE`).
const LEAST: usize = 32;
/// Rows of a full sort from which on groups are sorted one by one (PG `DEFAULT_MAX_FULL_SORT_GROUP_SIZE`).
const MOST: usize = 2 * LEAST;

/// A row that is not in a sort yet, with its keys.
struct Read {
    keys: Vec<Datum>,
    row: Row,
}

/// Rows that are sorted together.
struct Batch {
    top: Option<TopN>,
    rows: Vec<Row>,
    space: Option<SortSpace>,
}

struct IncrementalSortOp {
    input: Box<dyn RowSource>,
    keys: Vec<SortKeyRt>,
    presorted: usize,
    /// Only so many of the first rows are wanted, and so many went through sorts that are done.
    bound: Option<usize>,
    done: usize,
    /// The locks of each input row, when the input locks rows. Rows then end in a slot with their index here.
    locks: Vec<Vec<RowPosition>>,
    current: Option<Vec<RowPosition>>,
    /// Sorted rows to return next.
    ready: VecDeque<Row>,
    /// Rows of a full sort whose groups are sorted one by one.
    waiting: VecDeque<Row>,
    /// The first row of the group after the last batch.
    carried: Option<Read>,
    input_done: bool,
    ticks: u32,
    /// With statistics: the types of a row.
    measured: Option<Vec<TypeId>>,
    report: IncrementalReport,
}

impl IncrementalSortOp {
    fn input_locks(&self) -> Vec<RowPosition> {
        let mut all = Vec::new();
        self.input.positions(&mut all);
        all.retain(|p| p.locked);
        all
    }

    fn read(&mut self, ex: &mut Executor) -> Result<Option<Read>> {
        let Some(mut row) = self.input.next(ex)? else {
            self.input_done = true;
            return Ok(None);
        };
        ex.tick(&mut self.ticks)?;
        let keys = eval_keys(ex, &self.keys, &row)?;
        let locks = self.input_locks();
        if !locks.is_empty() {
            row.push(Datum::Int8(self.locks.len() as i64));
            self.locks.push(locks);
        }
        Ok(Some(Read { keys, row }))
    }

    /// Whether two rows with these keys are in one group.
    fn same_group(&self, ex: &mut Executor, a: &[Datum], b: &[Datum]) -> Result<bool> {
        let n = self.presorted;
        let (Some(keys), Some(a), Some(b)) = (self.keys.get(..n), a.get(..n), b.get(..n)) else { return Ok(false) };
        Ok(compare_keys(ex, keys, a, b)? == Ordering::Equal)
    }

    fn batch(&self, ex: &Executor, bound: Option<usize>) -> Batch {
        let space = self.measured.as_ref().map(|types| SortSpace::new(ex.cx, types.clone(), bound.map(|n| n as u64), false));
        Batch { top: bound.map(TopN::new), rows: Vec::new(), space }
    }

    fn add(&self, ex: &mut Executor, batch: &mut Batch, Read { keys, row }: Read) -> Result<()> {
        if let Some(space) = &mut batch.space {
            if !space.add(ex, &self.keys, &keys, &row)? {
                batch.space = None;
            }
        }
        match &mut batch.top {
            Some(top) => top.push(ex, &self.keys, keys, row),
            None => {
                batch.rows.push(row);
                Ok(())
            }
        }
    }

    fn sort(&self, ex: &mut Executor, batch: Batch, groups: impl FnOnce(&Self) -> GroupsReport) -> Result<(VecDeque<Row>, GroupsReport)> {
        let rows = match batch.top {
            Some(top) => top.into_sorted(ex, &self.keys)?,
            None => {
                let mut rows = batch.rows;
                sort_rows(ex, &self.keys, &mut rows)?;
                rows
            }
        };
        let mut report = groups(self);
        report.note(batch.space.map(SortSpace::finish));
        Ok((rows.into(), report))
    }

    fn note_done(&mut self, rows: usize) {
        self.done = self.done.saturating_add(rows).min(self.bound.unwrap_or(usize::MAX));
    }

    /// A full sort.
    fn load(&mut self, ex: &mut Executor) -> Result<()> {
        let left = self.bound.map(|b| b.saturating_sub(self.done));
        let least = left.map_or(LEAST, |n| n.clamp(1, LEAST));
        let mut batch = self.batch(ex, left.filter(|n| *n < LEAST));
        let mut rows = 0;
        // The keys of the last row of the least that is read.
        let mut last: Vec<Datum> = Vec::new();
        let mut carried = self.carried.take();
        loop {
            let next = match carried.take() {
                Some(first) => Some(first),
                None => self.read(ex)?,
            };
            let Some(read) = next else { break };
            if rows < least {
                rows += 1;
                if rows == least {
                    last.clone_from(&read.keys);
                }
                self.add(ex, &mut batch, read)?;
            } else if self.same_group(ex, &last, &read.keys)? {
                rows += 1;
                self.add(ex, &mut batch, read)?;
            } else {
                self.carried = Some(read);
                self.note_done(rows);
                break;
            }
            if rows > MOST {
                let bounded = batch.top.is_some();
                let (sorted, report) = self.sort(ex, batch, |s| s.report.full)?;
                (self.waiting, self.report.full) = (sorted, report);
                let rows = if bounded { rows.min(left.unwrap_or(rows)) } else { rows };
                return self.load_group(ex, rows);
            }
        }
        (self.ready, self.report.full) = self.sort(ex, batch, |s| s.report.full)?;
        Ok(())
    }

    /// A prefix sort of the first group of the rows that wait. `counted` rows are noted as done with the last of them.
    fn load_group(&mut self, ex: &mut Executor, mut counted: usize) -> Result<()> {
        let left = self.bound.map(|b| b.saturating_sub(self.done));
        let mut batch = self.batch(ex, left);
        let mut group: Vec<Datum> = Vec::new();
        let mut rows = 0;
        while let Some(row) = self.waiting.pop_front() {
            let keys = eval_keys(ex, &self.keys, &row)?;
            if rows == 0 {
                group.clone_from(&keys);
            } else if !self.same_group(ex, &group, &keys)? {
                self.waiting.push_front(row);
                break;
            }
            rows += 1;
            self.add(ex, &mut batch, Read { keys, row })?;
        }
        if self.waiting.is_empty() {
            // The group may go on in the input.
            while let Some(read) = self.read(ex)? {
                if !self.same_group(ex, &group, &read.keys)? {
                    self.carried = Some(read);
                    break;
                }
                counted += 1;
                self.add(ex, &mut batch, read)?;
            }
            rows = counted;
        }
        (self.ready, self.report.prefix) = self.sort(ex, batch, |s| s.report.prefix)?;
        self.note_done(rows);
        Ok(())
    }
}

impl RowSource for IncrementalSortOp {
    /// See `SortOp`.
    fn positions(&self, out: &mut Vec<RowPosition>) {
        match &self.current {
            Some(locks) => out.extend(locks),
            None => out.extend(self.input_locks().into_iter().map(|p| RowPosition { rowid: None, ..p })),
        }
    }

    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        while self.ready.is_empty() {
            if !self.waiting.is_empty() {
                self.load_group(ex, 0)?;
            } else if self.input_done {
                self.current = None;
                return Ok(None);
            } else {
                self.load(ex)?;
            }
        }
        let mut row = self.ready.pop_front();
        if !self.locks.is_empty() {
            let index = row.as_mut().and_then(Row::pop);
            self.current = match index {
                Some(Datum::Int8(i)) => self.locks.get(i as usize).cloned(),
                _ => None,
            };
        }
        Ok(row)
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        self.locks.clear();
        self.current = None;
        self.ready.clear();
        self.waiting.clear();
        self.carried = None;
        self.input_done = false;
        self.done = 0;
        self.input.rescan(ex, params)
    }

    fn set_tuple_bound(&mut self, _ex: &mut Executor, bound: Option<u64>) -> Result<()> {
        self.bound = bound.map(|b| usize::try_from(b).unwrap_or(usize::MAX));
        Ok(())
    }

    fn scan_counters(&self) -> ScanCounters {
        ScanCounters { incremental: self.measured.as_ref().map(|_| self.report), ..ScanCounters::default() }
    }
}

pub fn build_incremental_sort(node: &PlanNode, n: &SortNode, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let measured = b.stats.is_some().then(|| node.out_types());
    // It never returns its rows twice.
    b.take_rewinds();
    let input = b.child(&n.input)?;
    Ok(Box::new(IncrementalSortOp {
        input,
        keys: n.keys.iter().map(SortKeyRt::from_spec).collect(),
        presorted: n.presorted,
        bound: n.limit.map(|l| usize::try_from(l).unwrap_or(usize::MAX)),
        done: 0,
        locks: Vec::new(),
        current: None,
        ready: VecDeque::new(),
        waiting: VecDeque::new(),
        carried: None,
        input_done: false,
        ticks: 0,
        measured,
        report: IncrementalReport::default(),
    }))
}
