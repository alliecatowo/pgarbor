//! WindowAgg operator execution and partition processing, split from `node_window.rs`.
use super::*;

/// Compute all window results of one partition and return the rows with the results appended.
fn process_partition(
    ex: &mut Executor,
    spec: &WinSpec,
    bounds: &(Bd, Bd),
    rows: Vec<Row>,
    store: Option<&(SharedStore, WindowReads)>,
) -> Result<Vec<Row>> {
    let n = rows.len();
    let mut key_vals: Vec<Vec<Datum>> = Vec::with_capacity(n);
    for row in &rows {
        key_vals.push(eval_keys(ex, &spec.order_keys, row)?);
    }
    let order_types: Vec<(TypeId, Oid)> = spec.order_keys.iter().map(|k| (k.ty, k.collation)).collect();
    let peers = {
        let env: &dyn TypeEnv = &ex.se().env;
        compute_peers(env, &order_types, &key_vals)?
    };
    let mut peer_start = Vec::with_capacity(n);
    let mut peer_end = Vec::with_capacity(n);
    for i in 0..n {
        peer_start.push(peers.start(i));
        peer_end.push(peers.end(i));
    }
    let part = WinPartition { rows, peer_start, peer_end };

    let mut frames: Vec<WinFrame> = Vec::with_capacity(n);
    let mut counter = 0u32;
    for i in 0..n {
        ex.tick(&mut counter)?;
        frames.push(compute_frame(ex, spec, bounds, &key_vals, &peers, i)?);
    }

    if let Some((store, reads)) = store {
        store.borrow_mut().open();
        store.borrow_mut().window_partition(ex.cx, reads, &part.rows, &frames, &part.peer_end);
    }

    let mut cols: Vec<Vec<Datum>> = Vec::with_capacity(spec.funcs.len());
    for call in &spec.funcs {
        if call.is_agg {
            let volatile = volatile_input(ex, call)?;
            let values = if volatile { None } else { Some(call_arg_values(ex, call, &part.rows)?) };
            let input = WindowInput { call, rows: &part.rows, values };
            let excludes = spec.frame.exclusion != FrameExclusion::NoOthers;
            cols.push(if builtin_aggregate(call.func).is_some() {
                match &input.values {
                    Some(values) => agg_column(ex, call, values, &frames)?,
                    None => volatile_agg_column(ex, &input, excludes, &frames)?,
                }
            } else {
                let head_moves = !volatile && !matches!(spec.frame.start, FrameBound::UnboundedPreceding);
                let peers_share_result =
                    matches!(spec.frame.end, FrameBound::CurrentRow | FrameBound::UnboundedFollowing) && !excludes;
                let restarts = volatile && excludes;
                user_window_aggregate(ex, call, head_moves, peers_share_result, restarts, &input, &frames)?
            });
        } else if call.name == "ntile" {
            cols.push(ntile_column(ex, call, &part)?);
        } else if is_pure_window_function(&call.name) {
            let mut col = Vec::with_capacity(n);
            for (i, frame) in frames.iter().enumerate().take(n) {
                ex.tick(&mut counter)?;
                col.push(eval_window_func(ex, call, &part, i, frame)?);
            }
            cols.push(col);
        } else {
            return Err(PgError::internal(format!("unsupported window function {}", call.name)));
        }
    }

    let WinPartition { rows, .. } = part;
    let mut out = rows;
    for col in cols {
        for (row, v) in out.iter_mut().zip(col) {
            row.push(v);
        }
    }
    Ok(out)
}

/// What the rows of the current partition are still good for (PG `WindowAggStatus`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Status {
    Run,
    /// The run condition has ended, below the topmost window: the rows go on with NULL results.
    Pass,
    /// The run condition has ended in the topmost window: the rest of the partition is read and dropped.
    Discard,
}

/// The run condition of a window and what it does when it ends.
pub(super) struct Gate {
    pub(super) run_condition: Option<BoundExpr>,
    pub(super) filter: Option<BoundExpr>,
    pub(super) top: bool,
    pub(super) status: Status,
}

impl Gate {
    /// The row to return for `row`, which ends with `funcs` results; `None` to return none. Without a
    /// partition the topmost window has then returned its last row, and says so in `done`.
    fn admit(&mut self, ex: &mut Executor, mut row: Row, funcs: usize, partitioned: bool, done: &mut bool) -> Result<Option<Row>> {
        if *done || self.status == Status::Discard {
            return Ok(None);
        }
        if self.status == Status::Run && !eval_opt_qual(ex, &self.run_condition, &row)? {
            if !self.top {
                self.status = Status::Pass;
            } else if partitioned {
                self.status = Status::Discard;
                return Ok(None);
            } else {
                *done = true;
                return Ok(None);
            }
        }
        if self.status == Status::Pass {
            row.truncate(row.len().saturating_sub(funcs));
            row.extend(std::iter::repeat_with(|| Datum::Null).take(funcs));
        }
        Ok(eval_opt_qual(ex, &self.filter, &row)?.then_some(row))
    }
}

/// A function whose result for a row needs nothing of the rows after its peers.
#[derive(Clone, Copy)]
enum Running {
    RowNumber,
    Rank,
    DenseRank,
    /// `count` over the frame that starts with the partition and ends with the current row, or with its
    /// last peer.
    Count,
}

fn running(spec: &WinSpec, call: &WindowCall) -> Option<Running> {
    if !call.is_agg {
        return match call.name.as_str() {
            "row_number" => Some(Running::RowNumber),
            "rank" => Some(Running::Rank),
            "dense_rank" => Some(Running::DenseRank),
            _ => None,
        };
    }
    let frame = &spec.frame;
    let grows = matches!(frame.start, FrameBound::UnboundedPreceding)
        && matches!(frame.end, FrameBound::CurrentRow)
        && frame.exclusion == FrameExclusion::NoOthers;
    (matches!(call.func, 2147 | 2803) && builtin_aggregate(call.func).is_some() && grows).then_some(Running::Count)
}

/// A partition computed as it is read, so that a run condition ends the scan and not only the output.
pub(super) struct Stream {
    funcs: Vec<Running>,
    /// Whether a result depends on the peers after its row, which are then read first.
    peers_first: bool,
    key: Option<Vec<Datum>>,
    order: Option<Vec<Datum>>,
    /// Rows of the partition so far, the rank of the last one, and its dense rank.
    rows: i64,
    rank: i64,
    dense_rank: i64,
    counts: Vec<i64>,
    /// A row read ahead, with its partition and ORDER BY values.
    ahead: Option<(Row, Vec<Datum>, Vec<Datum>)>,
    ticks: u32,
}

impl Stream {
    fn new(spec: &WinSpec) -> Option<Stream> {
        let funcs: Vec<Running> = spec.funcs.iter().map(|call| running(spec, call)).collect::<Option<_>>()?;
        let peers_first = !matches!(spec.frame.units, FrameUnits::Rows) && funcs.iter().any(|f| matches!(f, Running::Count));
        let counts = vec![0; funcs.len()];
        Some(Stream { funcs, peers_first, key: None, order: None, rows: 0, rank: 0, dense_rank: 0, counts, ahead: None, ticks: 0 })
    }

    fn reset(&mut self) {
        (self.key, self.order, self.ahead) = (None, None, None);
        (self.rows, self.rank, self.dense_rank) = (0, 0, 0);
        self.counts.fill(0);
    }
}

type KeyedRow = (Row, Vec<Datum>, Vec<Datum>);

fn read_keyed(ex: &mut Executor, spec: &WinSpec, input: &mut dyn RowSource) -> Result<Option<KeyedRow>> {
    let Some(row) = input.next(ex)? else { return Ok(None) };
    let key = eval_exprs(ex, &spec.partition_by, &row)?;
    let order = eval_keys(ex, &spec.order_keys, &row)?;
    Ok(Some((row, key, order)))
}

/// WindowAgg operator: buffers one partition at a time (input is sorted by the partition keys).
pub(super) struct WindowAggOp {
    pub(super) spec: WinSpec,
    pub(super) input: Box<dyn RowSource>,
    /// The frame's start and end with their offsets, evaluated when the scan starts.
    pub(super) bounds: Option<(Bd, Bd)>,
    /// First row of the next partition, read ahead, with its partition key values.
    pub(super) pending: Option<(Row, Vec<Datum>)>,
    pub(super) input_done: bool,
    pub(super) done: bool,
    pub(super) out: VecDeque<Row>,
    /// Spilled output rows for a partition that exceeded `work_mem`.
    pub(super) out_spilled: Option<SpillRunReader>,
    /// Disk-usage, `temp_file_limit`, `log_temp_files`, and single-FD arena for spilled partitions.
    pub(super) spill_disk: SpillDiskUsage,
    /// With statistics: what it takes for the rows of a partition.
    pub(super) store: Option<(SharedStore, WindowReads)>,
    pub(super) gate: Gate,
    /// Set where a run condition can end the scan of a partition early.
    pub(super) stream: Option<Stream>,
}

/// Read buffer for one window partition that spills to temp storage when exceeding `work_mem`.
struct PartitionSpool {
    rows: Vec<Row>,
    writer: Option<SpillRunWriter>,
    bytes: usize,
    allowed_mem: usize,
}

impl PartitionSpool {
    fn new(allowed_mem: usize) -> Self {
        Self { rows: Vec::new(), writer: None, bytes: 0, allowed_mem }
    }

    fn is_empty(&self) -> bool {
        self.writer.is_none() && self.rows.is_empty()
    }

    fn push(&mut self, disk: &SpillDiskUsage, row: Row) -> Result<()> {
        if let Some(w) = &mut self.writer {
            w.push(&row)?;
            return Ok(());
        }
        self.bytes = self.bytes.saturating_add(estimate_row_bytes(&row));
        self.rows.push(row);
        if cfg!(not(target_arch = "wasm32")) && self.bytes > self.allowed_mem && self.rows.len() > 1 {
            let mut w = SpillRunWriter::create(disk.clone(), false)?;
            for r in self.rows.drain(..) {
                w.push(&r)?;
            }
            self.writer = Some(w);
        }
        Ok(())
    }

    fn into_rows(self) -> Result<(Vec<Row>, bool)> {
        match self.writer {
            None => Ok((self.rows, false)),
            Some(w) => {
                let mut reader = w.finish()?;
                let mut rows = Vec::new();
                while let Some(r) = reader.next()? {
                    rows.push(r);
                }
                Ok((rows, true))
            }
        }
    }
}

impl WindowAggOp {
    /// Read the next partition from the input and compute its output rows into `out` (or `out_spilled`).
    fn fill(&mut self, ex: &mut Executor) -> Result<()> {
        let bounds = match self.bounds.take() {
            Some(bounds) => bounds,
            None => {
                let frame = &self.spec.frame;
                let range = matches!(frame.units, FrameUnits::Range);
                (eval_bound(ex, range, &frame.start, true)?, eval_bound(ex, range, &frame.end, false)?)
            }
        };
        let bounds = self.bounds.insert(bounds);
        self.spill_disk.configure_from_context(ex.cx);
        let allowed_mem = work_mem(ex.cx).max(64 << 10);
        let mut spool = PartitionSpool::new(allowed_mem);
        let mut key: Vec<Datum> = Vec::new();
        if let Some((row, k)) = self.pending.take() {
            spool.push(&self.spill_disk, row)?;
            key = k;
        }
        while !self.input_done {
            let row = match self.input.next(ex)? {
                Some(r) => r,
                None => {
                    self.input_done = true;
                    break;
                }
            };
            let k = eval_exprs(ex, &self.spec.partition_by, &row)?;
            if spool.is_empty() {
                key = k;
                spool.push(&self.spill_disk, row)?;
                continue;
            }
            let same = {
                let env: &dyn TypeEnv = &ex.se().env;
                same_keys(env, &self.spec.part_types, &key, &k)?
            };
            if same {
                spool.push(&self.spill_disk, row)?;
            } else {
                self.pending = Some((row, k));
                break;
            }
        }
        if spool.is_empty() {
            self.done = true;
            return Ok(());
        }
        let (rows, spilled) = spool.into_rows()?;
        if spilled {
            self.spill_disk.flush_logs(ex.cx.se.services);
        }
        let produced = process_partition(ex, &self.spec, bounds, rows, self.store.as_ref())?;
        self.gate.status = Status::Run;
        let partitioned = !self.spec.partition_by.is_empty();
        if spilled {
            let mut out_writer = SpillRunWriter::create(self.spill_disk.clone(), false)?;
            for row in produced {
                if let Some(kept) = self.gate.admit(ex, row, self.spec.funcs.len(), partitioned, &mut self.done)? {
                    out_writer.push(&kept)?;
                }
            }
            self.out_spilled = Some(out_writer.finish()?);
        } else {
            for row in produced {
                let kept = self.gate.admit(ex, row, self.spec.funcs.len(), partitioned, &mut self.done)?;
                self.out.extend(kept);
            }
        }
        Ok(())
    }

    /// Read the next rows of `stream`, one or one group of peers, into `out`.
    fn advance(&mut self, ex: &mut Executor, stream: &mut Stream) -> Result<()> {
        let next = match stream.ahead.take() {
            Some(next) => Some(next),
            None if self.input_done => None,
            None => read_keyed(ex, &self.spec, self.input.as_mut())?,
        };
        let Some((row, key, order)) = next else {
            self.done = true;
            return Ok(());
        };
        let new_partition = match &stream.key {
            Some(last) => {
                let env: &dyn TypeEnv = &ex.se().env;
                !same_keys(env, &self.spec.part_types, last, &key)?
            }
            None => true,
        };
        ex.tick(&mut stream.ticks)?;
        if new_partition {
            stream.reset();
            self.gate.status = Status::Run;
        }
        if self.gate.status == Status::Discard {
            return Ok(());
        }
        let order_types: Vec<(TypeId, Oid)> = self.spec.order_keys.iter().map(|k| (k.ty, k.collation)).collect();
        let new_peers = match &stream.order {
            Some(last) => {
                let env: &dyn TypeEnv = &ex.se().env;
                !same_keys(env, &order_types, last, &order)?
            }
            None => true,
        };
        let mut group = vec![row];
        while stream.peers_first && !self.input_done {
            ex.tick(&mut stream.ticks)?;
            let Some((row, next_key, next_order)) = read_keyed(ex, &self.spec, self.input.as_mut())? else {
                self.input_done = true;
                break;
            };
            let peer = {
                let env: &dyn TypeEnv = &ex.se().env;
                same_keys(env, &self.spec.part_types, &key, &next_key)? && same_keys(env, &order_types, &order, &next_order)?
            };
            if !peer {
                stream.ahead = Some((row, next_key, next_order));
                break;
            }
            group.push(row);
        }
        if new_peers {
            stream.rank = stream.rows + 1;
            stream.dense_rank += 1;
        }
        stream.key = Some(key);
        stream.order = Some(order);
        if self.gate.status == Status::Run {
            for row in &group {
                for ((func, call), count) in stream.funcs.iter().zip(&self.spec.funcs).zip(&mut stream.counts) {
                    if !matches!(func, Running::Count) {
                        continue;
                    }
                    let args = row_args(ex, call, row)?;
                    if args.is_some_and(|args| !args.iter().any(|a| matches!(a, Datum::Null))) {
                        *count += 1;
                    }
                }
            }
        }
        let partitioned = !self.spec.partition_by.is_empty();
        for mut row in group {
            stream.rows += 1;
            row.extend(stream.funcs.iter().zip(&stream.counts).map(|(func, count)| {
                Datum::Int8(match func {
                    Running::RowNumber => stream.rows,
                    Running::Rank => stream.rank,
                    Running::DenseRank => stream.dense_rank,
                    Running::Count => *count,
                })
            }));
            let kept = self.gate.admit(ex, row, stream.funcs.len(), partitioned, &mut self.done)?;
            self.out.extend(kept);
        }
        Ok(())
    }
}

impl RowSource for WindowAggOp {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        loop {
            if let Some(row) = self.out.pop_front() {
                return Ok(Some(row));
            }
            if let Some(reader) = self.out_spilled.as_mut() {
                match reader.next()? {
                    Some(row) => return Ok(Some(row)),
                    None => {
                        self.out_spilled = None;
                        self.spill_disk.flush_logs(ex.cx.se.services);
                    }
                }
            }
            if self.done {
                return Ok(None);
            }
            match self.stream.take() {
                Some(mut stream) => {
                    let advanced = self.advance(ex, &mut stream);
                    self.stream = Some(stream);
                    advanced?;
                }
                None => self.fill(ex)?,
            }
        }
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        self.input.rescan(ex, params)?;
        self.bounds = None;
        self.pending = None;
        self.input_done = false;
        self.done = false;
        self.out.clear();
        self.out_spilled = None;
        self.spill_disk.flush_logs(ex.cx.se.services);
        self.spill_disk = SpillDiskUsage::new();
        self.gate.status = Status::Run;
        if let Some(stream) = &mut self.stream {
            stream.reset();
        }
        Ok(())
    }
}

pub fn build_window_agg(node: &PlanNode, n: &WindowAggNode, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let _ = node;
    let mut funcs = n.funcs.clone();
    for call in &mut funcs {
        // A function created over one of the built-in window functions is run as that one.
        let declared = b.cx.se.env.snapshot().function(call.func).filter(|f| !call.is_agg && f.oid >= FIRST_NORMAL_OID);
        match declared {
            Some(function) => {
                crate::perm::require_function_privilege(&b.cx.se, function)?;
                call.name = function.body.strip_prefix("window_").unwrap_or(&function.body).to_string();
            }
            None => crate::perm::require_builtin_privilege(&b.cx.se, call.func)?,
        }
    }
    let store = b.store(n.input.out_types()).map(|s| (s, WindowReads::new(&n.frame, &funcs, !n.order_by.is_empty())));
    let input = b.child(&n.input)?;
    let spec = WinSpec {
        partition_by: n.partition_by.clone(),
        part_types: n.partition_by.iter().map(|e| (e.ty, e.collation)).collect(),
        order_keys: n.order_by.iter().map(SortKeyRt::from_spec).collect(),
        frame: n.frame.clone(),
        funcs,
    };
    let gate = Gate { run_condition: n.run_condition.clone(), filter: n.filter.clone(), top: n.top, status: Status::Run };
    let stream = gate.run_condition.as_ref().and_then(|_| Stream::new(&spec));
    let out = VecDeque::new();
    Ok(Box::new(WindowAggOp {
        spec,
        input,
        bounds: None,
        pending: None,
        input_done: false,
        done: false,
        out,
        out_spilled: None,
        spill_disk: SpillDiskUsage::new(),
        store,
        gate,
        stream,
    }))
}

