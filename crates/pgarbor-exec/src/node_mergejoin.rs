//! Merge join (lease EXE-18). PG: `nodeMergejoin.c`. Layout: plan.rs `MergeJoinNode`; both inputs
//! arrive sorted by their keys (`left_keys`/`right_keys`: expression, `descending`, `nulls_first`).
//!
//! * Keys are evaluated per row over the child's row and compared pairwise with
//!   `compare::cmp_sort(env, ty, a, b, descending, nulls_first)`. A row with ANY NULL key never matches
//!   (its relative position still follows the sort order); NULL-key rows are passed through
//!   unmatched for the outer-join types.
//! * Standard merge: advance the side with the smaller key; on equal keys collect the whole group of
//!   equal-key rows of the RIGHT side into a buffer, then for every left row of the equal group pair it
//!   with each buffered right row, evaluating the residual `qual` over `left ++ right`; (re)use the
//!   buffered group for all left rows with the same key.
//! * Join types: `Inner`; `Left` (unmatched left rows emit `left ++ NULLs`); `Right` (unmatched right rows
//!   emit `NULLs ++ right`); `Full` (both); `Semi` (left row once at its first qualifying right row);
//!   `Anti` (left rows without any qualifying right row); `RightSemi` (right rows matching at least one
//!   qualifying left row, emitted once when the group drops in right order); `RightAnti` (unmatched right
//!   rows). A left row whose group matches by key but whose residual `qual` fails for every right row
//!   counts as unmatched.
//! * Output `left ++ right` (Semi/Anti: left only; RightSemi/RightAnti: right only). Emit lazily, one row per `next`.
//! * `rescan(params)` rescans both children and clears all buffers.
//!
//! Implementation notes: the left input is consumed one row at a time. Each left row is processed in
//! full by `process_left`, which pushes its output rows onto a pending queue that `next` drains one row
//! per call. Right rows are pulled through `pull_right` (with a one-row lookahead slot) and collected
//! into `group` while their keys equal the group key. Unmatched right rows of the Right/Full kinds are
//! emitted in the order the merge passes them (when skipped, or when their group is dropped), which keeps
//! the unmatched output in key order.
use std::cmp::Ordering;
use std::collections::VecDeque;

use pgarbor_common::{PgError, Result};
use pgarbor_plan::plan::{JoinType, MergeKey};
use pgarbor_sql::ir::{BoolOp, BoundExpr, ExprKind};
use pgarbor_types::join_key::{join_key_type, widen_join_key};
use pgarbor_types::compare;
use pgarbor_types::text::collate::with_collation;
use pgarbor_types::{oids, Datum};

use crate::eval;
use crate::runtime::{Executor, Row, RowSource};

/// Direct output slot descriptor so `MergeJoin` can emit projected rows without building an
/// intermediate concatenated `left ++ right` row.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProjSlot {
    FromOuter(usize),
    FromInner(usize),
}

#[cfg(test)]
impl ProjSlot {
    fn compile(exprs: &[BoundExpr], outer_width: usize, inner_width: usize) -> Option<Vec<Self>> {
        let mut plan = Vec::with_capacity(exprs.len());
        for expr in exprs {
            let ExprKind::InputRef(slot) = expr.kind else {
                return None;
            };
            let idx = slot as usize;
            if idx < outer_width {
                plan.push(Self::FromOuter(idx));
            } else if idx - outer_width < inner_width {
                plan.push(Self::FromInner(idx - outer_width));
            } else {
                return None;
            }
        }
        Some(plan)
    }

    #[inline]
    fn project_match(plan: &[Self], outer: &[Datum], inner: &[Datum]) -> Row {
        let mut row = Vec::with_capacity(plan.len());
        for &slot in plan {
            row.push(match slot {
                Self::FromOuter(i) => outer[i].clone(),
                Self::FromInner(i) => inner[i].clone(),
            });
        }
        row
    }

    #[inline]
    fn project_outer_padded(plan: &[Self], outer: &[Datum]) -> Row {
        let mut row = Vec::with_capacity(plan.len());
        for &slot in plan {
            row.push(match slot {
                Self::FromOuter(i) => outer[i].clone(),
                Self::FromInner(_) => Datum::Null,
            });
        }
        row
    }

    #[inline]
    fn project_inner_padded(plan: &[Self], inner: &[Datum]) -> Row {
        let mut row = Vec::with_capacity(plan.len());
        for &slot in plan {
            row.push(match slot {
                Self::FromOuter(_) => Datum::Null,
                Self::FromInner(i) => inner[i].clone(),
            });
        }
        row
    }

    #[inline]
    fn project_outer_only(plan: &[Self], outer: &[Datum]) -> Row {
        let mut row = Vec::with_capacity(plan.len());
        for &slot in plan {
            row.push(match slot {
                Self::FromOuter(i) => outer[i].clone(),
                Self::FromInner(_) => Datum::Null,
            });
        }
        row
    }

    #[inline]
    fn project_inner_only(plan: &[Self], inner: &[Datum]) -> Row {
        let mut row = Vec::with_capacity(plan.len());
        for &slot in plan {
            row.push(match slot {
                Self::FromInner(i) => inner[i].clone(),
                Self::FromOuter(_) => Datum::Null,
            });
        }
        row
    }
}

/// Fast-path descriptor for single-column integer merge joins (`int2`/`int4`/`int8`, lossless `i64`
/// widening, direct `InputRef` key extraction, no custom collation).
#[derive(Clone, Copy, Debug)]
struct FastIntKey {
    left_col: usize,
    right_col: usize,
    descending: bool,
    nulls_first: bool,
}

impl FastIntKey {
    fn compile(left_keys: &[MergeKey], right_keys: &[MergeKey]) -> Option<Self> {
        let ([lk], [rk]) = (left_keys, right_keys) else {
            return None;
        };
        let is_int = |ty_oid| matches!(ty_oid, oids::INT2 | oids::INT4 | oids::INT8);
        if !is_int(lk.expr.ty.oid) || !is_int(rk.expr.ty.oid) {
            return None;
        }
        if lk.descending != rk.descending || lk.nulls_first != rk.nulls_first {
            return None;
        }
        if lk.expr.collation != 0 || rk.expr.collation != 0 {
            return None;
        }
        let (ExprKind::InputRef(lcol), ExprKind::InputRef(rcol)) = (&lk.expr.kind, &rk.expr.kind) else {
            return None;
        };
        Some(Self {
            left_col: *lcol as usize,
            right_col: *rcol as usize,
            descending: lk.descending,
            nulls_first: lk.nulls_first,
        })
    }
}

#[inline]
fn extract_int_key(row: &[Datum], col: usize) -> Result<Option<i64>> {
    match row.get(col) {
        Some(Datum::Null) => Ok(None),
        Some(Datum::Int2(v)) => Ok(Some(i64::from(*v))),
        Some(Datum::Int4(v)) => Ok(Some(i64::from(*v))),
        Some(Datum::Int8(v)) => Ok(Some(*v)),
        _ => Err(PgError::internal("merge join integer key column missing or wrong type")),
    }
}

#[inline]
fn cmp_i64_dir(a: i64, b: i64, descending: bool) -> Ordering {
    let o = a.cmp(&b);
    if descending { o.reverse() } else { o }
}

/// Streaming state for the single-integer-key merge join fast path.
enum FastState {
    NeedLeft,
    EmitGroup { lrow: Row, pos: usize, matched: bool },
    Tail,
    Done,
}

/// One right-side row with its evaluated join keys.
struct RightEntry {
    row: Row,
    keys: Vec<Datum>,
    null_key: bool,
    matched: bool,
}

/// PG `check_constant_qual` for the constant-false / constant-null case: true when `qual`
/// evaluates to constant false or NULL (including a conjunction of constants containing one).
fn is_const_false_qual(q: &BoundExpr) -> bool {
    match &q.kind {
        ExprKind::Const(Datum::Bool(false) | Datum::Null) => true,
        ExprKind::Bool(b) if b.op == BoolOp::And => {
            b.args.iter().all(|a| matches!(&a.kind, ExprKind::Const(Datum::Bool(_) | Datum::Null)))
                && b.args.iter().any(|a| matches!(&a.kind, ExprKind::Const(Datum::Bool(false) | Datum::Null)))
        }
        _ => false,
    }
}

/// The merge join operator (owns copies of everything it needs; module docs).
struct MergeJoinOp {
    join: JoinType,
    left: Box<dyn RowSource>,
    right: Box<dyn RowSource>,
    left_keys: Vec<MergeKey>,
    right_keys: Vec<MergeKey>,
    qual: Option<BoundExpr>,
    /// PG `mj_ConstFalseJoin` for keyless `FULL JOIN` with constant false/NULL join qual:
    /// emit all unmatched right rows first, then all unmatched left rows, without evaluating `qual`.
    const_false_join: bool,
    const_false_started: bool,
    const_false_left: Option<Row>,
    left_width: usize,
    right_width: usize,
    /// Optional direct output projection plan (`FromOuter(i)` / `FromInner(i)`).
    #[cfg(test)]
    proj: Option<Vec<ProjSlot>>,
    /// Single-integer-key fast path state.
    fast_int: Option<FastIntKey>,
    /// Track per-row `matched` bits on `fast_group` (needed for Right/Full/RightSemi/RightAnti).
    fast_track_matched: bool,
    fast_group: Vec<Row>,
    fast_group_matched: Vec<bool>,
    fast_group_key: i64,
    fast_group_valid: bool,
    fast_right_next: Option<(Row, Option<i64>)>,
    fast_state: FastState,
    /// Buffered right rows whose keys all equal `group_keys` (non-NULL keys only).
    group: Vec<RightEntry>,
    group_keys: Vec<Datum>,
    group_valid: bool,
    /// Right row fetched but not yet consumed (lookahead).
    right_next: Option<RightEntry>,
    right_eof: bool,
    left_eof: bool,
    done: bool,
    /// Pending output rows.
    queue: VecDeque<Row>,
    ticks: u32,
    /// Pairs the qualification rejected.
    removed: u64,
}

/// `a ++ b` as a new row.
fn concat_rows(a: &[Datum], b: &[Datum]) -> Row {
    let mut out = Vec::with_capacity(a.len() + b.len());
    out.extend(a.iter().cloned());
    out.extend(b.iter().cloned());
    out
}

/// A row of `width` NULL slots.
fn null_row(width: usize) -> Row {
    vec![Datum::Null; width]
}

/// Evaluate the join keys over one row. Returns the key values and whether any of them is NULL.
fn eval_keys(ex: &mut Executor, keys: &[MergeKey], row: &[Datum]) -> Result<(Vec<Datum>, bool)> {
    let mut values = Vec::with_capacity(keys.len());
    let mut null_key = false;
    for k in keys {
        let v = eval::eval(ex, &k.expr, row)?;
        if v.is_null() {
            null_key = true;
        }
        values.push(v);
    }
    Ok((values, null_key))
}

impl MergeJoinOp {
    /// Compare a left key vector with a right key vector (NULL keys follow `descending` / `nulls_first`)
    /// using the left keys' types and ordering flags (`compare::cmp_sort`, PG `ExecQual`-free merge comparison).
    fn cmp_keys(&self, ex: &Executor, a: &[Datum], b: &[Datum]) -> Result<Ordering> {
        for (at, (k, (x, y))) in self.left_keys.iter().zip(a.iter().zip(b.iter())).enumerate() {
            // Two types of one family are compared in the wider one.
            let other = self.right_keys.get(at).map_or(k.expr.ty, |r| r.expr.ty);
            let ty = join_key_type(k.expr.ty, other).ok_or_else(|| PgError::internal("merge join key types differ"))?;
            let (x, y) = (widen_join_key(x.clone(), ty), widen_join_key(y.clone(), ty));
            let o = with_collation(&ex.se().env, k.expr.collation, |env| {
                compare::cmp_sort(env, ty, &x, &y, k.descending, k.nulls_first)
            })?;
            if o != Ordering::Equal {
                return Ok(o);
            }
        }
        Ok(Ordering::Equal)
    }

    /// Emit an unmatched right row (`NULLs ++ right` for Right/Full; `right` for RightAnti).
    fn emit_unmatched_right(&mut self, r: RightEntry) {
        match self.join {
            JoinType::Right | JoinType::Full => {
                let mut out = null_row(self.left_width);
                out.extend(r.row);
                self.queue.push_back(out);
            }
            JoinType::RightAnti => self.queue.push_back(r.row),
            _ => {}
        }
    }

    /// Discard the buffered group, emitting its unmatched rows for Right/Full/RightAnti joins
    /// or its matched rows for RightSemi joins (preserving right-side input order).
    fn drop_group(&mut self) {
        let group = std::mem::take(&mut self.group);
        for e in group {
            if self.join == JoinType::RightSemi {
                if e.matched {
                    self.queue.push_back(e.row);
                }
            } else if !e.matched {
                self.emit_unmatched_right(e);
            }
        }
        self.group_valid = false;
        self.group_keys.clear();
    }

    /// Next right row: the lookahead slot first, then the child.
    fn pull_right(&mut self, ex: &mut Executor) -> Result<Option<RightEntry>> {
        if let Some(r) = self.right_next.take() {
            return Ok(Some(r));
        }
        if self.right_eof {
            return Ok(None);
        }
        match self.right.next(ex)? {
            None => {
                self.right_eof = true;
                Ok(None)
            }
            Some(row) => {
                let (keys, null_key) = eval_keys(ex, &self.right_keys, &row)?;
                Ok(Some(RightEntry { row, keys, null_key, matched: false }))
            }
        }
    }

    /// Advance the right input for a left row with keys `lkeys` while no group is buffered: right rows
    /// smaller than `lkeys` are unmatched; the first right row not smaller either starts a group (when
    /// equal) or becomes the lookahead (when greater).
    fn load_group(&mut self, ex: &mut Executor, lkeys: &[Datum]) -> Result<()> {
        loop {
            let r = match self.pull_right(ex)? {
                Some(r) => r,
                None => return Ok(()),
            };
            if r.null_key {
                match self.cmp_keys(ex, lkeys, &r.keys)? {
                    Ordering::Less => {
                        self.right_next = Some(r);
                        return Ok(());
                    }
                    _ => {
                        self.emit_unmatched_right(r);
                        continue;
                    }
                }
            }
            match self.cmp_keys(ex, lkeys, &r.keys)? {
                Ordering::Less => {
                    self.right_next = Some(r);
                    return Ok(());
                }
                Ordering::Greater => {
                    self.emit_unmatched_right(r);
                }
                Ordering::Equal => {
                    self.group_keys = r.keys.clone();
                    self.group.push(r);
                    while let Some(nx) = self.pull_right(ex)? {
                        if nx.null_key {
                            self.right_next = Some(nx);
                            break;
                        }
                        if self.cmp_keys(ex, &self.group_keys, &nx.keys)? == Ordering::Equal {
                            self.group.push(nx);
                        } else {
                            self.right_next = Some(nx);
                            break;
                        }
                    }
                    self.group_valid = true;
                    return Ok(());
                }
            }
        }
    }

    /// Pair one left row with every buffered group row that satisfies `qual`. Returns whether any did.
    fn pair_group(&mut self, ex: &mut Executor, lrow: &Row) -> Result<bool> {
        let mut matched = false;
        for i in 0..self.group.len() {
            if self.join == JoinType::RightSemi && self.group[i].matched {
                continue;
            }
            let combined = concat_rows(lrow, &self.group[i].row);
            if !eval::eval_opt_qual(ex, &self.qual, &combined)? {
                self.removed += 1;
                continue;
            }
            matched = true;
            self.group[i].matched = true;
            match self.join {
                JoinType::Semi => {
                    self.queue.push_back(lrow.clone());
                    break;
                }
                JoinType::Anti => break,
                JoinType::RightSemi | JoinType::RightAnti => {
                    // Keep scanning the group so every matching right row is marked matched.
                    // RightSemi emits matched rows and RightAnti emits unmatched rows in drop_group.
                }
                _ => self.queue.push_back(combined),
            }
        }
        Ok(matched)
    }

    /// Process one complete left row (module docs): match it against the buffered group, advancing
    /// the right side as needed, and queue its output.
    fn process_left(&mut self, ex: &mut Executor, lrow: Row, lkeys: Vec<Datum>, null_key: bool) -> Result<()> {
        let mut matched = false;
        if !null_key {
            loop {
                if self.group_valid {
                    match self.cmp_keys(ex, &lkeys, &self.group_keys)? {
                        Ordering::Greater => self.drop_group(),
                        _ => break,
                    }
                } else {
                    self.load_group(ex, &lkeys)?;
                    break;
                }
            }
            if self.group_valid && self.cmp_keys(ex, &lkeys, &self.group_keys)? == Ordering::Equal {
                matched = self.pair_group(ex, &lrow)?;
            }
        }
        if !matched {
            match self.join {
                JoinType::Left | JoinType::Full => {
                    let mut out = lrow;
                    out.extend(null_row(self.right_width));
                    self.queue.push_back(out);
                }
                JoinType::Anti => self.queue.push_back(lrow),
                _ => {}
            }
        }
        Ok(())
    }

    /// Left input exhausted: flush the group and, for Right/Full/RightAnti joins, the remaining right rows.
    fn finish(&mut self, ex: &mut Executor) -> Result<()> {
        if self.group_valid {
            self.drop_group();
        }
        if matches!(self.join, JoinType::Right | JoinType::Full | JoinType::RightAnti) {
            if let Some(r) = self.right_next.take() {
                self.emit_unmatched_right(r);
            }
            while !self.right_eof {
                match self.right.next(ex)? {
                    Some(row) => {
                        let out = if self.join == JoinType::RightAnti {
                            row
                        } else {
                            let mut out = null_row(self.left_width);
                            out.extend(row);
                            out
                        };
                        self.queue.push_back(out);
                    }
                    None => self.right_eof = true,
                }
            }
        }
        self.done = true;
        Ok(())
    }
}

#[path = "node_mergejoin_fast.rs"]
mod node_mergejoin_fast;
pub use node_mergejoin_fast::build_merge_join;

#[cfg(test)]
#[path = "node_mergejoin_tests.rs"]
mod tests;
