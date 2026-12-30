//! `SortOp` `RowSource` implementation and `Limit` operator, split from `node_sort.rs`.
use super::*;

impl RowSource for SortOp {
    /// Locked rows alone: PG locks above a sort, while a scan below one is out of a cursor's reach.
    fn positions(&self, out: &mut Vec<RowPosition>) {
        match &self.current {
            Some(locks) => out.extend(locks),
            None => out.extend(self.input_locks().into_iter().map(|p| RowPosition { rowid: None, ..p })),
        }
    }

    fn sort_memory(&self, out: &mut Vec<(u64, u64, u64)>) {
        if !self.filled || self.spilled.is_some() || self.rows.is_empty() {
            return;
        }
        // Model PG 18.7 `BumpContext` (`src/backend/utils/mmgr/bump.c`, `tuplesort.c` "Caller tuples"):
        // dedicated blocks for chunks exceeding `allocChunkLimit` (8 KiB), doubling blocks for the rest.
        const INIT_BLOCK: u64 = 8 * 1024;
        const MAX_BLOCK: u64 = 8 * 1024 * 1024;
        const BLOCK_HDR: u64 = 32;
        const CHUNK_HDR: u64 = 8;
        let mut total_bytes: u64 = 0;
        let mut blocks: u64 = 0;
        let mut free_bytes: u64 = 0;
        let mut cur_free: u64 = 0;
        let mut next_block: u64 = INIT_BLOCK;
        for row in &self.rows {
            let payload: u64 = estimate_row_bytes(row) as u64;
            let chunk = ((payload + CHUNK_HDR) + 7) & !7;
            if chunk > INIT_BLOCK {
                let block = chunk + BLOCK_HDR;
                total_bytes += block;
                blocks += 1;
            } else if cur_free >= chunk {
                cur_free -= chunk;
                free_bytes -= chunk;
            } else {
                let block = next_block;
                next_block = (next_block * 2).min(MAX_BLOCK);
                total_bytes += block;
                blocks += 1;
                let avail = block.saturating_sub(BLOCK_HDR);
                let left = avail.saturating_sub(chunk);
                cur_free = left;
                free_bytes += left;
            }
        }
        out.push((total_bytes, blocks, free_bytes));
    }

    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if !self.filled {
            self.fill(ex)?;
        }
        if let Some(spilled) = &mut self.spilled {
            let next_row = match spilled {
                SpilledSort::SingleRun { reader, at_end } => {
                    if *at_end {
                        None
                    } else {
                        match reader.next()? {
                            Some(row) => Some(row),
                            None => {
                                *at_end = true;
                                None
                            }
                        }
                    }
                }
                SpilledSort::FinalMerge { readers, heap, finished } => {
                    if *finished {
                        None
                    } else {
                        match merge_next(ex, &self.keys, readers, heap)? {
                            Some(row) => Some(row),
                            None => {
                                *finished = true;
                                // Reclaim temporary run files as soon as the merge finishes.
                                readers.clear();
                                self.spill_disk.flush_logs(ex.cx.se.services);
                                None
                            }
                        }
                    }
                }
            };
            let Some(mut row) = next_row else {
                self.current = None;
                return Ok(None);
            };
            self.finish_row_locks(&mut row)?;
            return Ok(Some(row));
        }
        let Some(at) = self.walk.next(self.rows.len()) else {
            self.walk.end(self.rows.len());
            self.current = None;
            return Ok(None);
        };
        // Clone instead of taking: a rescan may re-emit the buffered rows.
        let mut row = self.rows[at].clone();
        self.finish_row_locks(&mut row)?;
        Ok(Some(row))
    }

    /// But for row locks, which no cursor takes that goes back.
    fn read_both_ways(&mut self) -> bool {
        let ok = self.input_locks().is_empty();
        if ok {
            self.scrollable = true;
        }
        ok
    }

    fn prev(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
        if let Some(SpilledSort::SingleRun { reader, at_end }) = &mut self.spilled {
            if *at_end {
                *at_end = false;
                let end = reader.pos();
                let row = reader.prev()?;
                reader.seek_pos(end)?;
                return Ok(row);
            }
            if reader.prev()?.is_none() {
                return Ok(None);
            }
            let end = reader.pos();
            let row = reader.prev()?;
            reader.seek_pos(end)?;
            return Ok(row);
        }
        Ok(self.walk.prev().map(|at| self.rows[at].clone()))
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        let no_params = params.is_empty();
        let can_reuse_storage = !matches!(self.spilled, Some(SpilledSort::FinalMerge { .. }));
        let reuse = self.filled && self.filled_no_params && no_params && self.filled_epoch == ex.epoch() && can_reuse_storage;
        self.cur_no_params = no_params;
        self.walk = Walk::default();
        self.current = None;
        if reuse {
            if let Some(SpilledSort::SingleRun { reader, at_end }) = &mut self.spilled {
                reader.rewind()?;
                *at_end = false;
            }
            return Ok(());
        }
        self.input.rescan(ex, params)?;
        self.rows.clear();
        self.spilled = None;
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
            self.spilled = None;
            self.walk = Walk::default();
            self.filled = false;
        }
        self.limit = bound;
        Ok(())
    }

    fn scan_counters(&self) -> ScanCounters {
        ScanCounters { sort: self.report, ..ScanCounters::default() }
    }

    fn take_partial(&mut self, ex: &mut Executor) -> Result<Option<Vec<crate::node_agg::PartialGroups>>> {
        // Pass partial aggregate states through when Sort sits between Gather Merge and Partial
        // HashAggregate; AggregateOp::combine orders the combined groups by its merge keys, while
        // Instrumented::take_partial records loops, rows, buffers, and timing on this Sort node.
        if self.limit.is_some() {
            return Ok(None);
        }
        self.input.take_partial(ex)
    }
}

pub fn build_sort(node: &PlanNode, n: &SortNode, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let rewinds = b.take_rewinds();
    let measured = b.stats.is_some().then(|| (node.out_types(), rewinds));
    let input = b.child(&n.input)?;
    let limit = n.limit.map(|l| usize::try_from(l).unwrap_or(usize::MAX));
    let keys: Vec<SortKeyRt> = n.keys.iter().map(SortKeyRt::from_spec).collect();
    let sort = SortOp {
        locks: Vec::new(),
        current: None,
        input,
        keys,
        limit,
        rows: Vec::new(),
        spilled: None,
        spill_disk: SpillDiskUsage::new(),
        rewinds,
        scrollable: false,
        walk: Walk::default(),
        filled: false,
        filled_epoch: 0,
        filled_no_params: true,
        cur_no_params: true,
        ticks: 0,
        measured,
        report: None,
    };
    Ok(Box::new(sort))
}

/// Why a limit gives no more rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Over {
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
pub(super) struct LastRow {
    row: Option<Row>,
    /// The reader has gone back from the first row: the input still stands on it (PG `LIMIT_WINDOWSTART`).
    before: bool,
}

/// Limit operator state (module docs).
pub(super) struct LimitOp {
    pub(super) input: Box<dyn RowSource>,
    pub(super) count: Option<BoundExpr>,
    pub(super) offset: Option<BoundExpr>,
    pub(super) with_ties: bool,
    pub(super) ties_keys: Vec<SortKeyRt>,
    /// The scan has evaluated its bounds (reset by `rescan`).
    pub(super) started: bool,
    /// Whether the scan is over; further calls return `None` without pulling input.
    pub(super) over: Over,
    pub(super) last: Option<LastRow>,
    /// Effective row limit of this scan; `None` = no limit.
    pub(super) limit: Option<u64>,
    /// Input rows still to discard for OFFSET.
    pub(super) to_skip: u64,
    /// Rows emitted by this scan so far.
    pub(super) emitted: u64,
    /// Tie keys of the last row counted by LIMIT (WITH TIES).
    pub(super) last_keys: Vec<Datum>,
    pub(super) ticks: u32,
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
    fn sort_memory(&self, out: &mut Vec<(u64, u64, u64)>) {
        self.input.sort_memory(out);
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
