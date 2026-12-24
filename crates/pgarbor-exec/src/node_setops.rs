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
//! Drain `right` into a multiset (`HashMap<key bytes, count>`), then stream `left`:
//! * `Intersect`: emit a left row the first time its key is seen if the key is present in `right`
//!   (distinct result); `IntersectAll`: each key is emitted `min(left_count, right_count)` times (emit
//!   while the remaining right count is > 0, decrementing it);
//! * `Except`: emit a left row the first time its key is seen if the key is ABSENT from `right`;
//!   `ExceptAll`: each key `max(left_count - right_count, 0)` times (skip the first `right_count`
//!   occurrences of the key, emit the rest, i.e. decrement a remaining-right counter per key).
//! Output order follows the left input (first occurrence order). Output row = left row layout.
//! `rescan(params)` restarts both children and clears state.
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet, VecDeque};

use pgarbor_common::{Oid, PgError, Result};
use pgarbor_plan::explain_fmt::ScanCounters;
use pgarbor_plan::plan::{DistinctNode, DistinctStrategy, PlanNode, SetOpCmd, SetOpNode};
use pgarbor_sql::ir::BoundExpr;
use pgarbor_types::compare::cmp_sort;
use pgarbor_types::{oids, Datum, TypeId};

use crate::build::BuildCtx;
use crate::hash_memory::HashMemory;
use crate::runtime::{Executor, Row, RowSource};
use crate::sortutil::{compare_keys, row_key_bytes, SortKeyRt};
use pgarbor_types::compare::{has_equality_key, not_distinct};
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
            let mut groups = VecDeque::new();
            while let Some(row) = self.fresh(ex)? {
                groups.push_back(row);
            }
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

/// INTERSECT / EXCEPT [ALL] operator (module docs). `right_counts` is the multiset of the right input,
/// consumed in place by the `*All` variants (the remaining count per key).
struct SetOpOp {
    cmd: SetOpCmd,
    left: Box<dyn RowSource>,
    right: Box<dyn RowSource>,
    key: KeySpec,
    right_counts: HashMap<Vec<u8>, u64>,
    right_drained: bool,
    /// The left input with its keys, read to its end before the first row is returned.
    left_rows: VecDeque<(Vec<u8>, Row)>,
    /// Distinct variants: keys already emitted from the left input.
    seen: HashSet<Vec<u8>>,
    counter: u32,
}

impl SetOpOp {
    /// Drain the right input into `right_counts` (once per pass).
    fn drain_right(&mut self, ex: &mut Executor) -> Result<()> {
        while let Some(row) = self.right.next(ex)? {
            ex.tick(&mut self.counter)?;
            let key = self.key.key(ex, &row)?;
            *self.right_counts.entry(key).or_insert(0) += 1;
        }
        self.right_drained = true;
        Ok(())
    }

    /// Whether a left row with this key is emitted. Consumes one right occurrence for the `*All`
    /// variants (PG: `nodeSetOp.c`, per-group counters `first_flag`/`numLeft`/`numRight`).
    fn admit(&mut self, key: Vec<u8>) -> bool {
        match self.cmd {
            SetOpCmd::Intersect => {
                let in_right = self.right_counts.contains_key(&key);
                in_right && self.seen.insert(key)
            }
            SetOpCmd::IntersectAll => match self.right_counts.get_mut(&key) {
                Some(c) if *c > 0 => {
                    *c -= 1;
                    true
                }
                _ => false,
            },
            SetOpCmd::Except => {
                let in_right = self.right_counts.contains_key(&key);
                !in_right && self.seen.insert(key)
            }
            SetOpCmd::ExceptAll => match self.right_counts.get_mut(&key) {
                // The first `right_count` occurrences cancel out against the right side.
                Some(c) if *c > 0 => {
                    *c -= 1;
                    false
                }
                _ => true,
            },
        }
    }
}

impl RowSource for SetOpOp {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        // PG `setop_fill_hash_table`: all of the left input, then the right one, unless the left was
        // empty. An error of a later row is raised even if a LIMIT above wants only the first.
        if !self.right_drained {
            while let Some(row) = self.left.next(ex)? {
                ex.tick(&mut self.counter)?;
                let key = self.key.key(ex, &row)?;
                self.left_rows.push_back((key, row));
            }
            if self.left_rows.is_empty() {
                return Ok(None);
            }
            self.drain_right(ex)?;
        }
        while let Some((key, row)) = self.left_rows.pop_front() {
            ex.tick(&mut self.counter)?;
            if self.admit(key) {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        self.left.rescan(ex, params)?;
        self.right.rescan(ex, params)?;
        self.right_counts.clear();
        self.right_drained = false;
        self.left_rows.clear();
        self.seen.clear();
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
        right_counts: HashMap::new(),
        right_drained: false,
        left_rows: VecDeque::new(),
        seen: HashSet::new(),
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
            right_counts: HashMap::new(),
            right_drained: false,
            left_rows: VecDeque::new(),
            seen: HashSet::new(),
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
}
