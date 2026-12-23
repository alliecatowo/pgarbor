//! The storage of rows a node keeps in `EXPLAIN ANALYZE` (PG `tuplestore_get_stats`): what PostgreSQL's `tuplestore.c`
//! takes for the same rows, in memory or, beyond `work_mem`, in a file. PGArbor itself keeps them in memory.
use std::cell::RefCell;
use std::rc::Rc;

use pgarbor_plan::explain_fmt::Space;
use pgarbor_plan::plan::{FrameSpec, WindowCall};
use pgarbor_sql::ir::{ExprKind, FrameBound, FrameExclusion, FrameUnits};
use pgarbor_types::physical::PAGE_SIZE;
use pgarbor_types::{Datum, TypeId};

use crate::context::ExecContext;
use crate::memory_model::{generation_chunk, minimal_tuple, work_mem, Slots};
use crate::window_funcs::WinFrame;

/// Pointers to rows a store starts with.
const FIRST_SLOTS: usize = 2048;
const SLOT: usize = 8;
/// `MINIMAL_TUPLE_DATA_OFFSET`, the start of a tuple that is not written, less the length word that is.
const UNWRITTEN: usize = 10 - 4;

/// A store a node writes and `PlanStream::actuals` reports.
pub(crate) type SharedStore = Rc<RefCell<StoreSpace>>;
/// The stores of the nodes, by their index in the actuals: one, or the two of a recursive union.
pub(crate) type NodeStores = Vec<(usize, Vec<SharedStore>)>;

/// What a node with these stores reports.
pub(crate) fn report(stores: &[SharedStore]) -> Option<Space> {
    match stores {
        [one] => one.borrow().report(),
        [working, next] => next.borrow().report_both(&working.borrow()),
        _ => None,
    }
}

/// One store.
#[derive(Clone, Debug)]
pub(crate) struct StoreSpace {
    types: Vec<TypeId>,
    /// `None` once a row had a size that is not known.
    slots: Option<Slots>,
    rows: usize,
    /// Memory of these rows, and their length in a file.
    held: i64,
    written: usize,
    /// The file can be read backwards too: a length word follows each row (PG `EXEC_FLAG_BACKWARD`).
    backward: bool,
    on_disk: bool,
    /// Whole pages are written as they fill, the last one when the file is read from its start.
    flushed: bool,
    peak: usize,
    used_disk: bool,
    /// PostgreSQL has made it, so that it is reported.
    open: bool,
}

impl StoreSpace {
    pub(crate) fn new(cx: &ExecContext, types: Vec<TypeId>) -> StoreSpace {
        StoreSpace {
            types,
            slots: Some(Slots::new(work_mem(cx), FIRST_SLOTS, SLOT)),
            rows: 0,
            held: 0,
            written: 0,
            backward: false,
            on_disk: false,
            flushed: false,
            peak: 0,
            used_disk: false,
            open: false,
        }
    }

    pub(crate) fn open(&mut self) {
        self.open = true;
    }

    pub(crate) fn add(&mut self, cx: &ExecContext, row: &[Datum]) {
        match minimal_tuple(cx, &self.types, row) {
            Some(tuple) => self.add_tuple(tuple),
            None => self.slots = None,
        }
    }

    fn in_file(&self, tuple: usize) -> usize {
        tuple - UNWRITTEN + if self.backward { 4 } else { 0 }
    }

    fn add_tuple(&mut self, tuple: usize) {
        let in_file = self.in_file(tuple);
        let Some(slots) = &mut self.slots else { return };
        self.written += in_file;
        self.flushed = false;
        if self.on_disk {
            return;
        }
        let chunk = generation_chunk(tuple) as i64;
        slots.used += chunk;
        self.held += chunk;
        slots.reserve(self.rows);
        self.rows += 1;
        self.peak = self.peak.max(slots.used as usize);
        if slots.full(self.rows) || slots.exhausted() {
            self.on_disk = true;
            self.used_disk = true;
            slots.used -= std::mem::take(&mut self.held);
            self.rows = 0;
        }
    }

    /// The oldest row, of this length, is not needed any more.
    fn drop_tuple(&mut self, tuple: usize) {
        let in_file = self.in_file(tuple);
        let Some(slots) = self.slots.as_mut().filter(|_| !self.on_disk) else { return };
        let chunk = generation_chunk(tuple) as i64;
        slots.used -= chunk;
        self.held -= chunk;
        self.written -= in_file;
        self.rows -= 1;
    }

    /// The rows are read again from the first.
    pub(crate) fn rewind(&mut self) {
        self.flushed = true;
    }

    /// Empty the store to fill it again. The most it ever took is what counts.
    pub(crate) fn clear(&mut self) {
        self.peak = self.peak_bytes();
        if let Some(slots) = &mut self.slots {
            slots.used -= std::mem::take(&mut self.held);
        }
        (self.rows, self.written, self.on_disk) = (0, 0, false);
    }

    /// The store is freed, and a new one made when the node runs again.
    pub(crate) fn renew(&mut self) {
        self.clear();
        (self.peak, self.used_disk, self.open) = (0, false, false);
    }

    fn peak_bytes(&self) -> usize {
        let file = match () {
            _ if !self.on_disk => 0,
            _ if self.flushed => self.written,
            _ => self.written / PAGE_SIZE * PAGE_SIZE,
        };
        let empty = self.slots.as_ref().map_or(0, |s| s.space() as usize);
        self.peak.max(file).max(if self.on_disk { 0 } else { empty })
    }

    pub(crate) fn report(&self) -> Option<Space> {
        self.slots.as_ref().filter(|_| self.open)?;
        Some(Space { disk: self.used_disk, kilobytes: self.peak_bytes().div_ceil(1024) as u64 })
    }

    /// The two stores of a recursive union, which are reported as one.
    pub(crate) fn report_both(&self, other: &StoreSpace) -> Option<Space> {
        let (a, b) = (self.slots.as_ref().map(|_| self.peak_bytes())?, other.slots.as_ref().map(|_| other.peak_bytes())?);
        let larger = if a > b { self } else { other };
        Some(Space { disk: larger.used_disk, kilobytes: (a + b).div_ceil(1024) as u64 })
    }

    /// The rows of one partition of a window. PostgreSQL reads them as it needs them, and drops those before the oldest
    /// row it can still be asked for.
    pub(crate) fn window_partition(&mut self, cx: &ExecContext, window: &WindowReads, rows: &[Vec<Datum>], frames: &[WinFrame], peer_end: &[usize]) {
        let tuples: Option<Vec<usize>> = rows.iter().map(|row| minimal_tuple(cx, &self.types, row)).collect();
        let Some(tuples) = tuples else {
            self.slots = None;
            return;
        };
        // PG's read pointer of a window function, or of an aggregate whose frame head moves, can go backwards.
        self.backward = window.calls.iter().any(|call| !matches!(call, Reads::Aggregate) || window.moves || window.excludes);
        let mut marks = vec![0; window.calls.len()];
        let (mut read, mut dropped) = (0, 0);
        for (i, frame) in frames.iter().enumerate() {
            let (needed, oldest) = window.reads(i, tuples.len(), frame, peer_end[i], &mut marks);
            // Once it is in a file, the rest of the partition follows at once.
            while read < tuples.len() && (read < needed || self.on_disk) {
                self.add_tuple(tuples[read]);
                read += 1;
            }
            while dropped + 1 < oldest.min(read) {
                self.drop_tuple(tuples[dropped]);
                dropped += 1;
            }
        }
        self.rewind();
        self.clear();
    }
}

/// How a function of a window moves over the rows of its partition.
#[derive(Clone, Copy, Debug)]
enum Reads {
    Aggregate,
    /// `row_number`, `rank`, `dense_rank`: the current row and the one before.
    Current,
    /// `percent_rank`, `cume_dist`: the same, and the number of rows.
    CurrentOfAll,
    /// `ntile`, or an offset that can change: any row at any time.
    All { count: bool },
    /// `lag`, `lead`: the row this far away.
    Offset(i64),
    /// `first_value`, `nth_value`: this row of the frame, from 0.
    FromStart(i64),
    /// `last_value`.
    End,
}

/// What the calls and the frame of a window read (PG `prepare_tuplestore`).
#[derive(Debug)]
pub(crate) struct WindowReads {
    calls: Vec<Reads>,
    /// The first row of the frame can move, or rows are left out of it.
    moves: bool,
    excludes: bool,
    /// The end of the frame, or of the peers, is found by reading up to the row behind it.
    finds_end: bool,
    finds_peers: bool,
}

impl WindowReads {
    pub(crate) fn new(frame: &FrameSpec, calls: &[WindowCall], ordered: bool) -> WindowReads {
        let by_value = !matches!(frame.units, FrameUnits::Rows);
        let offset = |call: &WindowCall, default: i64| match call.args.get(1).map(|e| &e.kind) {
            None => Some(default),
            Some(ExprKind::Const(Datum::Int4(n))) => Some(i64::from(*n)),
            Some(_) => None,
        };
        let reads = |call: &WindowCall| match call.name.as_str() {
            _ if call.is_agg => Reads::Aggregate,
            "row_number" | "rank" | "dense_rank" => Reads::Current,
            "percent_rank" | "cume_dist" => Reads::CurrentOfAll,
            "lag" => offset(call, 1).map_or(Reads::All { count: false }, |n| Reads::Offset(-n)),
            "lead" => offset(call, 1).map_or(Reads::All { count: false }, Reads::Offset),
            "first_value" => Reads::FromStart(0),
            "nth_value" => offset(call, 1).map_or(Reads::All { count: false }, |n| Reads::FromStart(n - 1)),
            "last_value" => Reads::End,
            _ => Reads::All { count: true },
        };
        WindowReads {
            calls: calls.iter().map(reads).collect(),
            moves: !matches!(frame.start, FrameBound::UnboundedPreceding),
            excludes: frame.exclusion != FrameExclusion::NoOthers,
            finds_end: by_value
                && match frame.end {
                    FrameBound::CurrentRow => ordered,
                    FrameBound::Preceding(_) | FrameBound::Following(_) => true,
                    FrameBound::UnboundedPreceding | FrameBound::UnboundedFollowing => false,
                },
            finds_peers: ordered && matches!(frame.exclusion, FrameExclusion::Group | FrameExclusion::Ties),
        }
    }

    /// For row `i` of `n`: how many rows have to be read, and the first one that no pointer has passed yet; the one before
    /// it stays, too. The pointer of a call stands behind the row it has marked, and only goes forward.
    fn reads(&self, i: usize, n: usize, frame: &WinFrame, peer_end: usize, marks: &mut [usize]) -> (usize, usize) {
        let mut needed = i + 1;
        let mut oldest = i + 1;
        if self.finds_end {
            needed = needed.max(frame.end + 1);
            oldest = oldest.min(frame.end + 1);
        }
        if self.finds_peers {
            needed = needed.max(peer_end + 1);
        }
        for (call, mark) in self.calls.iter().zip(marks) {
            let marked = match call {
                Reads::Aggregate => {
                    needed = needed.max(frame.end + 1);
                    match () {
                        _ if self.moves => Some(frame.start),
                        _ if self.excludes => None,
                        // It is not marked, but has been read.
                        _ => Some(i),
                    }
                }
                Reads::Current => Some(i),
                Reads::CurrentOfAll => {
                    needed = n;
                    Some(i)
                }
                Reads::All { count } => {
                    if *count {
                        needed = n;
                    }
                    None
                }
                Reads::Offset(offset) => match usize::try_from(i as i64 + offset) {
                    Ok(at) => {
                        needed = needed.max(at + 1);
                        Some(at).filter(|at| *at < n)
                    }
                    Err(_) => None,
                },
                Reads::FromStart(row) => usize::try_from(frame.start as i64 + row).ok().and_then(|mut at| {
                    // Rows that are left out of the frame are stepped over.
                    for &out in &frame.excluded {
                        at += usize::from(out <= at);
                    }
                    // PG reads the row before it knows whether the frame has it.
                    needed = needed.max(at.saturating_add(1));
                    Some(at).filter(|at| *at < frame.end)
                }),
                Reads::End if frame.end > frame.start => {
                    needed = needed.max(frame.end);
                    Some(if self.excludes { frame.start } else { frame.end - 1 })
                }
                Reads::End => None,
            };
            *mark = (*mark).max(marked.map_or(0, |row| row + 1));
            oldest = oldest.min(*mark);
        }
        (needed.min(n), oldest)
    }
}
