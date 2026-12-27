//! `Distinct` and `SetOp` operators (lease EXE-24). PG: `nodeUnique.c`, `nodeSetOp.c`,
//! `nodeAgg.c` (hashed DISTINCT).
//!
//! ## Distinct (`DistinctNode{strategy, input, key_slots}`)
//! Emits the FIRST input row of every distinct key, where the key = the values at `key_slots` compared
//! with NULLs EQUAL (`sortutil::row_key_bytes` over the input column types and `key_slots`).
//! * `Hashed`: a `HashSet` of key bytes; rows stream out as they are first seen.
//! * `Sorted`: input is ordered so equal keys are adjacent: compare with the previous emitted key
//!   (`compare::not_distinct` per slot) and emit only changes.
//! Output row = input row (junk columns are stripped by a `Project` above).
//!
//! ## SetOp (`SetOpNode{cmd, left, right}`; all slots compared, NULLs equal)
//! Group `left` by key, keeping the first row of each and its count, then count the `right` rows of
//! those keys. A group gives: `Intersect` one row if it is in `right`; `IntersectAll`
//! `min(left, right)` rows; `Except` one row if it is not in `right`; `ExceptAll`
//! `max(left - right, 0)` rows.
//! Output order follows the left input (first occurrence order, copies of a group together). Output row = left row layout.
//! `rescan(params)` restarts both children and clears state.
use std::cmp::Ordering;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};

use pgarbor_common::{Oid, PgError, Result};
use pgarbor_plan::explain_fmt::ScanCounters;
use pgarbor_plan::plan::{DistinctNode, DistinctStrategy, PlanNode, SetOpCmd, SetOpNode};
use pgarbor_sql::ir::BoundExpr;
use pgarbor_types::compare::cmp_sort;
use pgarbor_types::{oids, Datum, TypeId};

use crate::build::BuildCtx;
use crate::hash_memory::HashMemory;
use crate::node_agg::{
    hash_choose_num_buckets, resolve_set_hash_procs, tuple_hash, SimpleHashOrder, DEFAULT_HASH_ENTRY_SIZE,
};
use crate::runtime::{Executor, Row, RowSource};
use crate::sortutil::{compare_keys, row_key_bytes, SortKeyRt};
use pgarbor_types::compare::{has_equality_key, not_distinct};
use pgarbor_types::keycodec::KeyColumn;
use pgarbor_types::text::collate::with_collation;

/// The slots that form a row key, with their types (`types[i]` is the type of `slots[i]`).
/// Keys are compared with `row_key_bytes`, so equal bytes <=> NULLs-equal SQL equality.
struct KeySpec {
    types: Vec<TypeId>,
    collations: Vec<Oid>,
    slots: Vec<usize>,
}

impl KeySpec {
    fn key(&self, ex: &Executor, row: &[Datum]) -> Result<Vec<u8>> {
        row_key_bytes(ex, &self.types, &self.collations, &self.slots, row)
    }

    /// `IS NOT DISTINCT FROM` over the key slots of two rows, stopping at the first column that differs
    /// as PG does. Anonymous records are compared by their ordering, which is what PG deduplicates them by.
    fn not_distinct(&self, ex: &Executor, a: &[Datum], b: &[Datum]) -> Result<bool> {
        for (i, (&slot, &ty)) in self.slots.iter().zip(&self.types).enumerate() {
            let collation = self.collations.get(i).copied().unwrap_or(0);
            let (Some(x), Some(y)) = (a.get(slot), b.get(slot)) else {
                return Err(PgError::internal("DISTINCT key slot out of range"));
            };
            let equal = with_collation(&ex.se().env, collation, |env| {
                if ty.oid == oids::RECORD {
                    Ok(cmp_sort(env, ty, x, y, false, false)? == Ordering::Equal)
                } else {
                    not_distinct(env, ty, x, y)
                }
            })?;
            if !equal {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// DISTINCT / DISTINCT ON operator (module docs).
struct DistinctOp {
    /// `true` for `DistinctStrategy::Hashed`, `false` for `Sorted`.
    hashed: bool,
    input: Box<dyn RowSource>,
    key: KeySpec,
    /// Hashed mode: keys already met.
    seen: HashSet<Vec<u8>>,
    /// Hashed mode: the first row of each group, once all the input has been read.
    groups: Option<VecDeque<Row>>,
    /// Sorted mode: key of the previous input row.
    last: Option<Vec<u8>>,
    /// Sorted mode over a type whose keys do not tell which values are equal (cube) or anonymous
    /// records: the row last returned, which the next one is compared with as PG's `Unique` does.
    emitted: Option<Row>,
    /// Whether the key types are such; looked up at the first row.
    by_comparison: Option<bool>,
    counter: u32,
    /// Memory of the hash table, when statistics are collected.
    memory: Option<HashMemory>,
    /// Key columns + PG hash support procs for `simplehash` emission ordering (`union:550`).
    key_cols: Vec<KeyColumn>,
    hash_procs: Option<Vec<Oid>>,
    expected: f64,
}

impl DistinctOp {
    fn compares_rows(&mut self, ex: &Executor) -> Result<bool> {
        if let Some(known) = self.by_comparison {
            return Ok(known);
        }
        let mut found = false;
        for &ty in &self.key.types {
            found |= ty.oid == oids::RECORD || !has_equality_key(&ex.se().env, ty)?;
        }
        self.by_comparison = Some(found);
        Ok(found)
    }
}

impl DistinctOp {
    /// The next input row that starts a group.
    fn fresh(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        loop {
            let row = match self.input.next(ex)? {
                Some(r) => r,
                None => return Ok(None),
            };
            ex.tick(&mut self.counter)?;
            if !self.hashed && self.compares_rows(ex)? {
                if let Some(last) = &self.emitted {
                    if self.key.not_distinct(ex, last, &row)? {
                        continue;
                    }
                }
                self.emitted = Some(row.clone());
                return Ok(Some(row));
            }
            let key = self.key.key(ex, &row)?;
            if self.hashed {
                if self.seen.insert(key) {
                    if let Some(memory) = &mut self.memory {
                        let keys: Vec<Datum> = self.key.slots.iter().filter_map(|s| row.get(*s).cloned()).collect();
                        if memory.add_group(ex.cx, 0, &self.key.types, &keys).is_none() {
                            self.memory = None;
                        }
                    }
                    return Ok(Some(row));
                }
            } else {
                // Sorted input: equal keys are adjacent, so only the previous row is compared.
                let fresh = self.last.as_ref() != Some(&key);
                self.last = Some(key);
                if fresh {
                    return Ok(Some(row));
                }
            }
        }
    }

}

impl RowSource for DistinctOp {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        // A hash table is filled before the first group comes out, as PG's HashAggregate does, so that an error from
        // a later row is raised under LIMIT too. Without keys there is one group, and PG stops at its first row.
        if !self.hashed || self.key.slots.is_empty() {
            return self.fresh(ex);
        }
        if self.groups.is_none() {
            let mut rows = Vec::new();
            let mut order = self.hash_procs.as_ref().map(|_| {
                SimpleHashOrder::new(hash_choose_num_buckets(
                    DEFAULT_HASH_ENTRY_SIZE,
                    self.expected,
                    crate::memory_model::hash_mem(ex.cx),
                ))
            });
            while let Some(row) = self.fresh(ex)? {
                if let (Some(procs), Some(ord)) = (self.hash_procs.as_ref(), order.as_mut()) {
                    let vals: Vec<Datum> = self
                        .key
                        .slots
                        .iter()
                        .map(|&s| row.get(s).cloned().unwrap_or(Datum::Null))
                        .collect();
                    match tuple_hash(ex, &self.key_cols, procs, &vals) {
                        Ok(h) => ord.insert(h, rows.len()),
                        Err(e) if e.sqlstate == pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED => {
                            order = None;
                        }
                        Err(e) => return Err(e),
                    }
                }
                rows.push(row);
            }
            let groups = if let Some(ord) = order {
                let mut slots: Vec<Option<Row>> = rows.into_iter().map(Some).collect();
                ord.emit_order()
                    .into_iter()
                    .filter_map(|idx| slots.get_mut(idx).and_then(Option::take))
                    .collect()
            } else {
                VecDeque::from(rows)
            };
            self.groups = Some(groups);
        }
        Ok(self.groups.as_mut().and_then(VecDeque::pop_front))
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        self.input.rescan(ex, params)?;
        self.seen.clear();
        self.groups = None;
        self.last = None;
        self.emitted = None;
        if let Some(memory) = &mut self.memory {
            memory.clear();
        }
        Ok(())
    }

    fn scan_counters(&self) -> ScanCounters {
        ScanCounters { hash_kilobytes: self.memory.as_ref().and_then(HashMemory::kilobytes), ..ScanCounters::default() }
    }
}

/// INTERSECT / EXCEPT [ALL] operator (module docs). Only one row of each distinct left key is held,
/// with the number of its occurrences on both sides (PG `nodeSetOp.c`, hashed).
struct SetOpOp {
    cmd: SetOpCmd,
    left: Box<dyn RowSource>,
    right: Box<dyn RowSource>,
    key: KeySpec,
    /// Index into `groups` of every left key.
    index: HashMap<Vec<u8>, usize>,
    /// The groups in the order the left input first showed them; emitted ones are removed.
    groups: VecDeque<SetOpGroup>,
    filled: bool,
    /// Copies of the front group's row still to be returned.
    pending: u64,
    counter: u32,
}

struct SetOpGroup {
    row: Row,
    left: u64,
    right: u64,
}

impl SetOpOp {
    /// Read both inputs: all of the left one, then the right one unless the left was empty
    /// (PG `setop_fill_hash_table`).
    fn fill(&mut self, ex: &mut Executor) -> Result<()> {
        while let Some(row) = self.left.next(ex)? {
            ex.tick(&mut self.counter)?;
            let key = self.key.key(ex, &row)?;
            match self.index.entry(key) {
                Entry::Occupied(e) => {
                    if let Some(group) = self.groups.get_mut(*e.get()) {
                        group.left += 1;
                    }
                }
                Entry::Vacant(e) => {
                    e.insert(self.groups.len());
                    self.groups.push_back(SetOpGroup { row, left: 1, right: 0 });
                }
            }
        }
        if !self.groups.is_empty() {
            while let Some(row) = self.right.next(ex)? {
                ex.tick(&mut self.counter)?;
                let key = self.key.key(ex, &row)?;
                if let Some(group) = self.index.get(&key).and_then(|&i| self.groups.get_mut(i)) {
                    group.right += 1;
                }
            }
        }
        self.index = HashMap::new();
        self.filled = true;
        Ok(())
    }

    /// How many rows a group gives.
    fn copies(&self, group: &SetOpGroup) -> u64 {
        match self.cmd {
            SetOpCmd::Intersect => u64::from(group.right > 0),
            SetOpCmd::IntersectAll => group.left.min(group.right),
            SetOpCmd::Except => u64::from(group.right == 0),
            SetOpCmd::ExceptAll => group.left.saturating_sub(group.right),
        }
    }
}

impl RowSource for SetOpOp {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        // An error of a later row is raised even if a LIMIT above wants only the first.
        if !self.filled {
            self.fill(ex)?;
        }
        while let Some(group) = self.groups.front() {
            ex.tick(&mut self.counter)?;
            if self.pending == 0 {
                self.pending = self.copies(group);
                if self.pending == 0 {
                    self.groups.pop_front();
                    continue;
                }
            }
            self.pending -= 1;
            return Ok(if self.pending == 0 {
                self.groups.pop_front().map(|g| g.row)
            } else {
                Some(group.row.clone())
            });
        }
        Ok(None)
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        self.left.rescan(ex, params)?;
        self.right.rescan(ex, params)?;
        self.index.clear();
        self.groups.clear();
        self.filled = false;
        self.pending = 0;
        Ok(())
    }
}

/// One sorted input of a [`MergedSetOp`].
struct SortedSide {
    input: Box<dyn RowSource>,
    /// The row after those that were counted.
    next: Option<Row>,
    started: bool,
}

impl SortedSide {
    fn new(input: Box<dyn RowSource>) -> SortedSide {
        SortedSide { input, next: None, started: false }
    }

    fn peek(&mut self, ex: &mut Executor) -> Result<Option<&Row>> {
        if !self.started {
            self.started = true;
            self.next = self.input.next(ex)?;
        }
        Ok(self.next.as_ref())
    }

    /// Go past the rows that are equal to `row`, and count them.
    fn count(&mut self, ex: &mut Executor, keys: &[SortKeyRt], row: &Row, counter: &mut u32) -> Result<u64> {
        let mut n = 0;
        while let Some(next) = self.peek(ex)? {
            if compare_keys(ex, keys, next, row)? != Ordering::Equal {
                break;
            }
            ex.tick(counter)?;
            n += 1;
            self.next = self.input.next(ex)?;
        }
        Ok(n)
    }
}

/// INTERSECT / EXCEPT [ALL] of inputs that are sorted on all columns (PG `setop_retrieve_sorted`).
struct MergedSetOp {
    cmd: SetOpCmd,
    sides: [SortedSide; 2],
    /// One for each column, so that a row is its own key.
    keys: Vec<SortKeyRt>,
    /// A row, and how often it is still to be returned.
    row: Row,
    copies: u64,
    counter: u32,
}

impl RowSource for MergedSetOp {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        while self.copies == 0 {
            let [left, right] = &mut self.sides;
            let Some(row) = left.peek(ex)?.cloned() else { return Ok(None) };
            let of_left = left.count(ex, &self.keys, &row, &mut self.counter)?;
            while let Some(other) = right.peek(ex)? {
                if compare_keys(ex, &self.keys, other, &row)? != Ordering::Less {
                    break;
                }
                ex.tick(&mut self.counter)?;
                right.next = right.input.next(ex)?;
            }
            let of_right = right.count(ex, &self.keys, &row, &mut self.counter)?;
            self.copies = match self.cmd {
                SetOpCmd::Intersect => u64::from(of_right > 0),
                SetOpCmd::IntersectAll => of_left.min(of_right),
                SetOpCmd::Except => u64::from(of_right == 0),
                SetOpCmd::ExceptAll => of_left.saturating_sub(of_right),
            };
            self.row = row;
        }
        self.copies -= 1;
        Ok(Some(self.row.clone()))
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        for side in &mut self.sides {
            side.input.rescan(ex, params)?;
            (side.next, side.started) = (None, false);
        }
        self.copies = 0;
        Ok(())
    }
}

/// Build a `Distinct` operator (module docs). Key slots are validated against the input width.
pub fn build_distinct(node: &PlanNode, n: &DistinctNode, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let _ = node;
    let mut slots: Vec<usize> = Vec::with_capacity(n.key_slots.len());
    let mut types: Vec<TypeId> = Vec::with_capacity(n.key_slots.len());
    for &s in &n.key_slots {
        let i = s as usize;
        let col = n
            .input
            .out
            .get(i)
            .ok_or_else(|| PgError::internal(format!("DISTINCT key slot {s} out of range")))?;
        slots.push(i);
        types.push(col.ty);
    }
    let hashed = matches!(n.strategy, DistinctStrategy::Hashed);
    // The table is sized for the groups expected, which are the rows the node shows.
    let expected = node.est.rows;
    let key_cols: Vec<KeyColumn> = types
        .iter()
        .enumerate()
        .map(|(i, &ty)| KeyColumn {
            ty,
            desc: false,
            nulls_first: false,
            collation: n.collations.get(i).copied().unwrap_or(0),
        })
        .collect();
    let hash_procs = if hashed { resolve_set_hash_procs(&b.cx.se.env, &key_cols) } else { None };
    let memory = if hashed && b.stats.is_some() { HashMemory::new(b.cx, &[(types.len(), expected)], &[], &[]) } else { None };
    let input = b.child(&n.input)?;
    Ok(Box::new(DistinctOp {
        hashed,
        input,
        key: KeySpec { types, collations: n.collations.clone(), slots },
        seen: HashSet::new(),
        groups: None,
        last: None,
        emitted: None,
        by_comparison: None,
        counter: 0,
        memory,
        key_cols,
        hash_procs,
        expected,
    }))
}

/// Build an INTERSECT / EXCEPT operator (module docs). Both inputs must have the same width; all
/// slots form the key.
pub fn build_setop(node: &PlanNode, n: &SetOpNode, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let _ = node;
    let width = n.left.width();
    if n.right.width() != width {
        return Err(PgError::internal("set operation inputs have different column counts"));
    }
    let types: Vec<TypeId> = n.left.out_types();
    let slots: Vec<usize> = (0..width).collect();
    let left = b.child(&n.left)?;
    let right = b.child(&n.right)?;
    if n.sorted {
        let key = |(i, ty): (usize, &TypeId)| SortKeyRt {
            expr: BoundExpr::input_ref(i as u32, *ty),
            ty: *ty,
            collation: n.collations.get(i).copied().unwrap_or(0),
            descending: false,
            nulls_first: false,
            using_op: None,
        };
        let keys = types.iter().enumerate().map(key).collect();
        return Ok(Box::new(MergedSetOp { cmd: n.cmd, sides: [SortedSide::new(left), SortedSide::new(right)], keys, row: Vec::new(), copies: 0, counter: 0 }));
    }
    Ok(Box::new(SetOpOp {
        cmd: n.cmd,
        left,
        right,
        key: KeySpec { types, collations: n.collations.clone(), slots },
        index: HashMap::new(),
        groups: VecDeque::new(),
        filled: false,
        pending: 0,
        counter: 0,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;
    use crate::runtime::Runtime;
    use pgarbor_types::context::IoConfig;
    use std::cell::Cell;

    /// Rows served from memory (stands in for a child operator).
    struct VecSource {
        rows: Vec<Row>,
        pos: usize,
    }

    impl RowSource for VecSource {
        fn next(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
            if self.pos < self.rows.len() {
                self.pos += 1;
                Ok(Some(self.rows[self.pos - 1].clone()))
            } else {
                Ok(None)
            }
        }
        fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
            self.pos = 0;
            Ok(())
        }
    }

    fn ints(vals: &[i32]) -> Vec<Row> {
        vals.iter().map(|v| vec![Datum::Int4(*v)]).collect()
    }

    fn to_ints(rows: &[Row]) -> Vec<i32> {
        rows.iter()
            .map(|r| match &r[0] {
                Datum::Int4(v) => *v,
                _ => panic!("test expects int4 values"),
            })
            .collect()
    }

    fn key1() -> KeySpec {
        KeySpec { types: vec![TypeId::INT4], collations: Vec::new(), slots: vec![0] }
    }

    fn setop(cmd: SetOpCmd, left: Vec<Row>, right: Vec<Row>) -> SetOpOp {
        SetOpOp {
            cmd,
            left: Box::new(VecSource { rows: left, pos: 0 }),
            right: Box::new(VecSource { rows: right, pos: 0 }),
            key: key1(),
            index: HashMap::new(),
            groups: VecDeque::new(),
            filled: false,
            pending: 0,
            counter: 0,
        }
    }

    fn distinct(hashed: bool, input: Vec<Row>) -> DistinctOp {
        DistinctOp {
            hashed,
            input: Box::new(VecSource { rows: input, pos: 0 }),
            key: key1(),
            seen: HashSet::new(),
            groups: None,
            last: None,
            emitted: None,
            by_comparison: None,
            counter: 0,
            memory: None,
            key_cols: Vec::new(),
            hash_procs: None,
            expected: 0.0,
        }
    }

    fn drain(ex: &mut Executor, op: &mut dyn RowSource) -> Result<Vec<Row>> {
        let mut out = Vec::new();
        while let Some(r) = op.next(ex)? {
            out.push(r);
        }
        Ok(out)
    }

    /// Run `f` with a real executor over an in-memory transaction and bootstrapped catalog.
    fn run_ex<T>(f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
        let cell = Cell::new(1u128);
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let g = NoGuc;
        let s = NoServices;
        let mut txn = MemTxn::new();
        let se = SessionEnv::new(env, IoConfig::default(), &g, &s, &cell, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);
        f(&mut ex)
    }

    #[test]
    fn hashed_distinct_keeps_first_row_nulls_equal() -> Result<()> {
        let rows = vec![
            vec![Datum::Int4(1)],
            vec![Datum::Null],
            vec![Datum::Int4(1)],
            vec![Datum::Null],
            vec![Datum::Int4(2)],
        ];
        let got = run_ex(|ex| {
            let mut op = distinct(true, rows.clone());
            drain(ex, &mut op)
        })?;
        assert_eq!(got.len(), 3);
        assert_eq!(got[0], vec![Datum::Int4(1)]);
        assert_eq!(got[1], vec![Datum::Null]);
        assert_eq!(got[2], vec![Datum::Int4(2)]);
        Ok(())
    }

    #[test]
    fn sorted_distinct_only_compares_adjacent_rows() -> Result<()> {
        // Sorted input: 1 1 2 2 2 3 -> 1 2 3. A repeat after a different key is emitted again,
        // which is the defined behavior of the sorted strategy on unsorted input.
        let got = run_ex(|ex| {
            let mut op = distinct(false, ints(&[1, 1, 2, 2, 2, 3]));
            drain(ex, &mut op)
        })?;
        assert_eq!(to_ints(&got), vec![1, 2, 3]);
        let got = run_ex(|ex| {
            let mut op = distinct(false, ints(&[1, 2, 1]));
            drain(ex, &mut op)
        })?;
        assert_eq!(to_ints(&got), vec![1, 2, 1]);
        Ok(())
    }

    #[test]
    fn intersect_all_emits_min_counts() -> Result<()> {
        let got = run_ex(|ex| {
            let mut op = setop(SetOpCmd::IntersectAll, ints(&[1, 1, 1, 2, 3]), ints(&[1, 1, 2, 2]));
            drain(ex, &mut op)
        })?;
        assert_eq!(to_ints(&got), vec![1, 1, 2]);
        Ok(())
    }

    #[test]
    fn except_all_emits_max_counts() -> Result<()> {
        let got = run_ex(|ex| {
            let mut op = setop(SetOpCmd::ExceptAll, ints(&[1, 1, 1, 2, 3]), ints(&[1, 2, 2, 4]));
            drain(ex, &mut op)
        })?;
        assert_eq!(to_ints(&got), vec![1, 1, 3]);
        Ok(())
    }

    #[test]
    fn intersect_and_except_are_distinct_in_left_order() -> Result<()> {
        let got = run_ex(|ex| {
            let mut op = setop(SetOpCmd::Intersect, ints(&[3, 1, 3, 2, 1]), ints(&[1, 3, 3]));
            drain(ex, &mut op)
        })?;
        assert_eq!(to_ints(&got), vec![3, 1]);
        let got = run_ex(|ex| {
            let mut op = setop(SetOpCmd::Except, ints(&[3, 1, 3, 2, 1]), ints(&[1]));
            drain(ex, &mut op)
        })?;
        assert_eq!(to_ints(&got), vec![3, 2]);
        Ok(())
    }

    #[test]
    fn setop_rescan_restarts_both_inputs() -> Result<()> {
        let got = run_ex(|ex| {
            let mut op = setop(SetOpCmd::IntersectAll, ints(&[1, 2]), ints(&[1, 2]));
            let first = drain(ex, &mut op)?;
            op.rescan(ex, &[])?;
            let second = drain(ex, &mut op)?;
            Ok((first, second))
        })?;
        assert_eq!(to_ints(&got.0), vec![1, 2]);
        assert_eq!(to_ints(&got.1), vec![1, 2]);
        Ok(())
    }

    #[test]
    fn nondeterministic_collation_distinct_and_setops_keep_first_row() -> Result<()> {
        use pgarbor_catalog::ddl::ext_spec::{DefItem, DefVal, QName};
        let (mut kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let def = |name: &str, val: &str| DefItem {
            name: name.to_string(),
            value: Some(DefVal::Str(val.to_string())),
            pos: None,
            arg_pos: None,
        };
        let mut coll_oid = 0;
        let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| {
            coll_oid = t
                .create_collation(
                    false,
                    &QName::new(None, "ci"),
                    None,
                    &[def("provider", "icu"), def("locale", "und-u-ks-level2"), def("deterministic", "false")],
                )?
                .expect("ci collation");
            Ok(())
        })?;
        let text_rows = |xs: &[&str]| -> Vec<Row> { xs.iter().map(|s| vec![Datum::Text((*s).into())]).collect() };
        let key_ci = || KeySpec { types: vec![TypeId::TEXT], collations: vec![coll_oid], slots: vec![0] };
        let run = |f: &mut dyn FnMut(&mut Executor) -> Result<Vec<Row>>| -> Result<Vec<Row>> {
            let cell = Cell::new(1u128);
            let g = NoGuc;
            let s = NoServices;
            let mut txn = MemTxn::new();
            let se = SessionEnv::new(env.clone(), IoConfig::default(), &g, &s, &cell, 0, 0);
            let mut cx = ExecContext::new(&mut txn, se);
            let mut rt = Runtime::default();
            let mut ex = Executor::new(&mut rt, &mut cx);
            f(&mut ex)
        };
        for hashed in [true, false] {
            let got = run(&mut |ex| {
                let mut op = DistinctOp {
                    hashed,
                    input: Box::new(VecSource { rows: text_rows(&["B", "b", ""]), pos: 0 }),
                    key: key_ci(),
                    seen: HashSet::new(),
                    groups: None,
                    last: None,
                    emitted: None,
                    by_comparison: None,
                    counter: 0,
                    memory: None,
                    key_cols: Vec::new(),
                    hash_procs: None,
                    expected: 0.0,
                };
                drain(ex, &mut op)
            })?;
            assert_eq!(got, text_rows(&["B", ""]));
        }
        let inter = run(&mut |ex| {
            let mut op = SetOpOp {
                cmd: SetOpCmd::Intersect,
                left: Box::new(VecSource { rows: text_rows(&["b", "x"]), pos: 0 }),
                right: Box::new(VecSource { rows: text_rows(&["B"]), pos: 0 }),
                key: key_ci(),
                index: HashMap::new(),
                groups: VecDeque::new(),
                filled: false,
                pending: 0,
                counter: 0,
            };
            drain(ex, &mut op)
        })?;
        assert_eq!(inter, text_rows(&["b"]));
        let exc = run(&mut |ex| {
            let mut op = SetOpOp {
                cmd: SetOpCmd::Except,
                left: Box::new(VecSource { rows: text_rows(&["b", "x"]), pos: 0 }),
                right: Box::new(VecSource { rows: text_rows(&["B"]), pos: 0 }),
                key: key_ci(),
                index: HashMap::new(),
                groups: VecDeque::new(),
                filled: false,
                pending: 0,
                counter: 0,
            };
            drain(ex, &mut op)
        })?;
        assert_eq!(exc, text_rows(&["x"]));
        Ok(())
    }
}
