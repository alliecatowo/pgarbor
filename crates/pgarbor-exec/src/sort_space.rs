//! The method and space of a sort in `EXPLAIN ANALYZE` (PG `tuplesort_get_stats`): those PostgreSQL's `tuplesort.c` has
//! for the same rows, which it sorts in memory, keeps the first few of in a heap, or writes to tapes and merges.
//! PGArbor itself sorts in memory.
use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, VecDeque};

use pgarbor_common::Result;
use pgarbor_plan::explain_fmt::{SortMethod, SortReport, Space};
use pgarbor_types::context::TypeEnv;
use pgarbor_types::physical::{max_align, stored_size, PAGE_SIZE};
use pgarbor_types::{Datum, TypeId};

use crate::context::ExecContext;
use crate::memory_model::{minimal_tuple, set_chunk, work_mem, Slots};
use crate::runtime::Executor;
use crate::sortutil::{compare_keys, SortKeyRt};

/// `INITIAL_MEMTUPSIZE` and `sizeof(SortTuple)`.
const FIRST_SLOTS: usize = 1024;
const SLOT: usize = 24;
/// A bound above this is not used.
const LARGEST_BOUND: u64 = (i32::MAX / 2) as u64;
/// `MINIMAL_TUPLE_DATA_OFFSET`: the start of a tuple that is not written to tape.
const UNWRITTEN: usize = 10;
/// A length word on tape.
const LENGTH: usize = 4;
/// What a tape block holds besides its links.
const PAYLOAD: usize = PAGE_SIZE - 16;
/// `MERGE_BUFFER_SIZE`.
const MERGE_BUFFER: usize = 32 * PAGE_SIZE;
/// `SLAB_SLOT_SIZE`.
const SLAB_SLOT: usize = 1024;

/// A row of a sort that needs only the first few.
#[derive(Debug)]
struct Held {
    keys: Vec<Datum>,
    /// Memory given back with the row.
    space: i64,
}

#[derive(Debug)]
enum Phase {
    /// All rows are in memory. A bounded sort knows them by their keys.
    Memory { held: Vec<Held> },
    /// The first rows of those so far, the last of them on top.
    Heap { held: Vec<Held> },
    Tapes(Tapes),
}

/// What a sort has taken so far.
#[derive(Debug)]
pub(crate) struct SortSpace {
    types: Vec<TypeId>,
    /// A single column is sorted by its values alone. By reference, their memory is not counted.
    by_value: Option<bool>,
    bound: Option<usize>,
    /// The result can be read again, so the last merge is written, too.
    rewinds: bool,
    slots: Slots,
    phase: Phase,
    /// Rows in memory with their memory and their length on tape.
    rows: usize,
    row_space: i64,
    run: Run,
}

impl SortSpace {
    pub(crate) fn new(cx: &ExecContext, types: Vec<TypeId>, bound: Option<u64>, rewinds: bool) -> SortSpace {
        let by_value = match types.as_slice() {
            [only] => Some(cx.se.env.type_info(only.oid).is_some_and(|t| t.byval)),
            _ => None,
        };
        SortSpace {
            types,
            by_value,
            bound: bound.filter(|b| *b <= LARGEST_BOUND).map(|b| b as usize),
            rewinds,
            slots: Slots::new(work_mem(cx).max(64 << 10), FIRST_SLOTS, SLOT),
            phase: Phase::Memory { held: Vec::new() },
            rows: 0,
            row_space: 0,
            run: Run::default(),
        }
    }

    /// Whether `add` needs the keys of its row.
    pub(crate) fn is_bounded(&self) -> bool {
        self.bound.is_some()
    }

    /// Add a row; with its keys for a bounded sort. False if its size is not known, which ends the count.
    pub(crate) fn add(&mut self, ex: &mut Executor, sort: &[SortKeyRt], keys: &[Datum], row: &[Datum]) -> Result<bool> {
        let Some((counted, returned, written)) = self.row_size(ex.cx, row) else { return Ok(false) };
        self.slots.used += counted;
        match &mut self.phase {
            Phase::Memory { held } => {
                self.slots.reserve(self.rows);
                self.rows += 1;
                self.row_space += counted;
                self.run.add(written);
                if let Some(bound) = self.bound {
                    held.push(Held { keys: keys.to_vec(), space: returned });
                    if self.rows > bound * 2 || (self.rows > bound && self.slots.exhausted()) {
                        let rows = std::mem::take(held);
                        self.start_heap(ex, sort, bound, rows)?;
                        return Ok(true);
                    }
                }
                if self.slots.full(self.rows) || self.slots.exhausted() {
                    let tapes = Tapes::new(&mut self.slots);
                    self.phase = Phase::Tapes(tapes);
                    self.write_run(false);
                }
            }
            Phase::Heap { held } => {
                let row = Held { keys: keys.to_vec(), space: returned };
                let replaces = match held.first() {
                    Some(top) => compare_keys(ex, sort, &row.keys, &top.keys)? == Ordering::Less,
                    None => false,
                };
                self.slots.used -= if replaces { replace_top(ex, sort, held, row)? } else { returned };
            }
            Phase::Tapes(_) => {
                self.rows += 1;
                self.row_space += counted;
                self.run.add(written);
                self.write_run(false);
            }
        }
        Ok(true)
    }

    /// PG `make_bounded_heap`. The memory of rows that leave the heap here stays counted.
    fn start_heap(&mut self, ex: &mut Executor, sort: &[SortKeyRt], bound: usize, rows: Vec<Held>) -> Result<()> {
        let mut held: Vec<Held> = Vec::with_capacity(bound);
        for row in rows {
            if held.len() < bound {
                insert(ex, sort, &mut held, row)?;
            } else if match held.first() {
                Some(top) => compare_keys(ex, sort, &row.keys, &top.keys)? == Ordering::Less,
                None => false,
            } {
                replace_top(ex, sort, &mut held, row)?;
            } else {
                self.slots.used -= row.space;
            }
        }
        self.phase = Phase::Heap { held };
        Ok(())
    }

    /// Memory counted for a row, memory given back when it is dropped, and its length on tape.
    fn row_size(&self, cx: &ExecContext, row: &[Datum]) -> Option<(i64, i64, usize)> {
        let lengths = if self.rewinds { 2 * LENGTH } else { LENGTH };
        let (Some(by_value), [ty, ..], [value, ..]) = (self.by_value, self.types.as_slice(), row) else {
            let tuple = minimal_tuple(cx, &self.types, row)?;
            // Rows of a bounded sort can be freed one by one, so they are in another kind of context.
            let space = if self.bound.is_some() { set_chunk(tuple) } else { max_align(tuple) } as i64;
            return Some((space, space, tuple - UNWRITTEN + lengths));
        };
        Some(match value {
            Datum::Null => (0, 0, lengths),
            _ if by_value => (0, 0, 8 + lengths),
            value => {
                let size = stored_size(&cx.se.env, ty.oid, value).ok()?;
                (0, set_chunk(size) as i64, size + lengths)
            }
        })
    }

    /// PG `dumptuples`: the rows in memory become a run once they fill it, or at the end.
    fn write_run(&mut self, at_end: bool) {
        let Phase::Tapes(tapes) = &mut self.phase else { return };
        let full = self.slots.full(self.rows) || self.slots.exhausted();
        if (full || at_end) && (self.rows > 0 || tapes.runs == 0) {
            tapes.write_run(std::mem::take(&mut self.run));
            self.slots.used -= std::mem::take(&mut self.row_space);
            self.rows = 0;
        }
    }

    pub(crate) fn finish(mut self) -> SortReport {
        self.write_run(true);
        let (method, disk, used) = match self.phase {
            Phase::Memory { .. } => (SortMethod::Quicksort, false, self.slots.used),
            Phase::Heap { .. } => (SortMethod::TopN, false, self.slots.used),
            Phase::Tapes(tapes) => {
                let slab = self.by_value != Some(true);
                let (method, blocks) = tapes.merge(&self.slots, slab, self.rewinds);
                (method, true, (blocks * PAGE_SIZE) as i64)
            }
        };
        // PostgreSQL only notes a sort that took some memory.
        match u64::try_from(used) {
            Ok(used) if used > 0 => SortReport { method, space: Space { disk, kilobytes: used.div_ceil(1024) } },
            _ => SortReport { method: SortMethod::InProgress, space: Space { disk: false, kilobytes: 0 } },
        }
    }
}

/// Whether `a` stands above `b` in a heap whose top is the last row.
fn above(ex: &mut Executor, sort: &[SortKeyRt], a: &Held, b: &Held) -> Result<bool> {
    Ok(compare_keys(ex, sort, &a.keys, &b.keys)? == Ordering::Greater)
}

fn insert(ex: &mut Executor, sort: &[SortKeyRt], heap: &mut Vec<Held>, row: Held) -> Result<()> {
    heap.push(row);
    let mut at = heap.len() - 1;
    while at > 0 {
        let parent = (at - 1) / 2;
        if !above(ex, sort, &heap[at], &heap[parent])? {
            break;
        }
        heap.swap(at, parent);
        at = parent;
    }
    Ok(())
}

/// Put `row` in the place of the top, whose memory is returned.
fn replace_top(ex: &mut Executor, sort: &[SortKeyRt], heap: &mut [Held], row: Held) -> Result<i64> {
    let Some(top) = heap.first_mut() else { return Ok(0) };
    let space = std::mem::replace(top, row).space;
    let mut at = 0;
    loop {
        let mut child = 2 * at + 1;
        if child >= heap.len() {
            break;
        }
        if child + 1 < heap.len() && above(ex, sort, &heap[child + 1], &heap[child])? {
            child += 1;
        }
        if !above(ex, sort, &heap[child], &heap[at])? {
            break;
        }
        heap.swap(at, child);
        at = child;
    }
    Ok(space)
}

/// Sorted rows on a tape.
#[derive(Clone, Copy, Debug, Default)]
struct Run {
    rows: u64,
    bytes: u64,
}

impl Run {
    fn add(&mut self, bytes: usize) {
        self.rows += 1;
        self.bytes += bytes as u64;
    }

    /// Length of row `i`: only that of all rows is known, and each is taken to have its share.
    fn row(&self, i: u64) -> usize {
        let end = |n: u64| u128::from(self.bytes) * u128::from(n) / u128::from(self.rows.max(1));
        (end(i + 1) - end(i)) as usize
    }
}

/// The blocks of the file all tapes are in (PG `LogicalTapeSet`). Blocks that were read are used again.
#[derive(Debug, Default)]
struct Blocks {
    free: BinaryHeap<Reverse<usize>>,
    allocated: usize,
    /// The end of the file.
    written: usize,
}

impl Blocks {
    fn take(&mut self) -> usize {
        self.free.pop().map_or_else(
            || {
                self.allocated += 1;
                self.allocated - 1
            },
            |Reverse(block)| block,
        )
    }

    fn write(&mut self, block: usize) {
        self.written = self.written.max(block + 1);
    }
}

#[derive(Debug, Default)]
struct Tape {
    blocks: Vec<usize>,
    /// Bytes in the last block.
    filled: usize,
    runs: VecDeque<Run>,
    /// Once it is read: the next block, the bytes read ahead of their use, and the most of them.
    next: usize,
    ahead: usize,
    buffer: usize,
}

impl Tape {
    fn write(&mut self, file: &mut Blocks, mut bytes: usize) {
        if self.blocks.is_empty() {
            self.blocks.push(file.take());
        }
        while bytes > 0 {
            if self.filled == PAYLOAD {
                let next = file.take();
                self.blocks.last().into_iter().for_each(|b| file.write(*b));
                self.blocks.push(next);
                self.filled = 0;
            }
            let n = bytes.min(PAYLOAD - self.filled);
            self.filled += n;
            bytes -= n;
        }
    }

    /// The last block is written when the tape is done.
    fn flush(&self, file: &mut Blocks) {
        self.blocks.last().into_iter().for_each(|b| file.write(*b));
    }

    fn rewind(&mut self, file: &mut Blocks, buffer: usize) {
        self.flush(file);
        self.buffer = buffer.max(PAGE_SIZE) / PAGE_SIZE * PAGE_SIZE;
        self.fill(file);
    }

    fn fill(&mut self, file: &mut Blocks) {
        let mut read = 0;
        while let Some(block) = self.blocks.get(self.next) {
            file.free.push(Reverse(*block));
            self.next += 1;
            read += if self.next == self.blocks.len() { self.filled } else { PAYLOAD };
            if self.buffer <= read + PAGE_SIZE {
                break;
            }
        }
        self.ahead += read;
    }

    fn read(&mut self, file: &mut Blocks, mut bytes: usize) {
        while self.ahead < bytes && self.next < self.blocks.len() {
            bytes -= std::mem::take(&mut self.ahead);
            self.fill(file);
        }
        self.ahead = self.ahead.saturating_sub(bytes);
    }
}

/// The tapes of a sort that does not fit in memory.
#[derive(Debug)]
struct Tapes {
    most: usize,
    file: Blocks,
    output: Vec<Tape>,
    /// Runs written to them.
    runs: usize,
}

impl Tapes {
    /// PG `inittapes`: the tapes take memory from the rows, if there is enough.
    fn new(slots: &mut Slots) -> Tapes {
        let most = (slots.allowed() as usize / (2 * PAGE_SIZE + MERGE_BUFFER)).clamp(6, 500);
        let buffers = (most * PAGE_SIZE) as i64;
        if buffers + slots.space() < slots.allowed() {
            slots.used += buffers;
        }
        Tapes { most, file: Blocks::default(), output: Vec::new(), runs: 0 }
    }

    /// The tape the next run goes to.
    fn next_tape(&mut self) -> usize {
        let tape = self.runs % self.most;
        if tape == self.output.len() {
            self.output.push(Tape::default());
        }
        self.runs += 1;
        tape
    }

    fn write_run(&mut self, run: Run) {
        let tape = self.next_tape();
        let tape = &mut self.output[tape];
        // A run ends with an empty length word.
        tape.write(&mut self.file, run.bytes as usize + LENGTH);
        tape.runs.push_back(run);
    }

    /// PG `mergeruns`: the method and the blocks of the file.
    fn merge(mut self, slots: &Slots, slab: bool, rewinds: bool) -> (SortMethod, usize) {
        let mut used = slots.used - slots.space() + set_chunk(self.output.len() * SLOT) as i64;
        if slab {
            used += ((self.output.len() + 1) * SLAB_SLOT) as i64;
        }
        let memory = usize::try_from(slots.allowed() - used).unwrap_or(0);
        loop {
            let mut input = std::mem::take(&mut self.output);
            let mut runs = std::mem::take(&mut self.runs);
            // PG `merge_read_buffer_size`.
            let outputs = runs.div_ceil(input.len().max(1)).min(self.most);
            let buffer = memory.saturating_sub(outputs * PAGE_SIZE) / input.len().max(1);
            let last = !rewinds && runs <= input.len();
            if last {
                // The last merge happens while the rows are read.
                input.iter().for_each(|tape| tape.flush(&mut self.file));
                return (SortMethod::ExternalMerge, self.file.written);
            }
            for tape in &mut input {
                tape.rewind(&mut self.file, buffer);
            }
            while runs > 0 {
                runs -= self.merge_one(&mut input);
            }
            if self.runs <= 1 {
                self.output.iter().for_each(|tape| tape.flush(&mut self.file));
                return (SortMethod::ExternalSort, self.file.written);
            }
        }
    }

    /// Merge the next run of every tape into one. Returns how many there were. The rows of each are taken to be spread
    /// evenly over the result.
    fn merge_one(&mut self, input: &mut [Tape]) -> usize {
        let to = self.next_tape();
        let mut merged = Run::default();
        let runs: Vec<(usize, Run)> =
            input.iter_mut().enumerate().filter_map(|(i, tape)| tape.runs.pop_front().map(|run| (i, run))).collect();
        // The share of its rows before the next one of each run, by which they are taken in turn.
        let share = |run: &Run, row: u64| (u128::from(2 * row + 1) << 64) / u128::from(2 * run.rows.max(1));
        let mut next = BinaryHeap::new();
        for (i, (tape, run)) in runs.iter().enumerate() {
            input[*tape].read(&mut self.file, run.row(0));
            next.push(Reverse((share(run, 0), i, 0u64)));
        }
        while let Some(Reverse((_, i, row))) = next.pop() {
            let (tape, run) = &runs[i];
            self.output[to].write(&mut self.file, run.row(row));
            if row + 1 < run.rows {
                input[*tape].read(&mut self.file, run.row(row + 1));
                next.push(Reverse((share(run, row + 1), i, row + 1)));
            } else {
                input[*tape].read(&mut self.file, LENGTH);
            }
            merged.rows += 1;
            merged.bytes += run.row(row) as u64;
        }
        self.output[to].write(&mut self.file, LENGTH);
        self.output[to].runs.push_back(merged);
        runs.len()
    }
}
