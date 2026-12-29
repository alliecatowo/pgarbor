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
use pgarbor_plan::explain_fmt::ScanCounters;
use pgarbor_plan::plan::{JoinType, MergeJoinNode, MergeKey, PlanNode};
use pgarbor_sql::ir::{BoolOp, BoundExpr, ExprKind};
use pgarbor_types::join_key::{join_key_type, widen_join_key};
use pgarbor_types::compare;
use pgarbor_types::text::collate::with_collation;
use pgarbor_types::{oids, Datum};

use crate::build::BuildCtx;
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

    /// Emit an unmatched right row using direct projection when configured.
    fn fast_emit_unmatched_right(&mut self, rrow: Row) {
        match self.join {
            JoinType::Right | JoinType::Full => {
                #[cfg(test)]
                if let Some(plan) = &self.proj {
                    self.queue.push_back(ProjSlot::project_inner_padded(plan, &rrow));
                    return;
                }
                let mut out = null_row(self.left_width);
                out.extend(rrow);
                self.queue.push_back(out);
            }
            JoinType::RightAnti => {
                #[cfg(test)]
                if let Some(plan) = &self.proj {
                    self.queue.push_back(ProjSlot::project_inner_only(plan, &rrow));
                    return;
                }
                self.queue.push_back(rrow);
            }
            _ => {}
        }
    }

    /// Format an unmatched right row directly (for Tail streaming without queue overhead).
    #[inline]
    fn fast_format_unmatched_right(&self, rrow: Row) -> Row {
        if self.join == JoinType::RightAnti {
            #[cfg(test)]
            if let Some(plan) = &self.proj {
                return ProjSlot::project_inner_only(plan, &rrow);
            }
            rrow
        } else {
            #[cfg(test)]
            if let Some(plan) = &self.proj {
                return ProjSlot::project_inner_padded(plan, &rrow);
            }
            let mut out = null_row(self.left_width);
            out.extend(rrow);
            out
        }
    }

    /// Format an unmatched left row directly.
    #[inline]
    fn fast_format_unmatched_left(&self, lrow: Row) -> Row {
        match self.join {
            JoinType::Anti => {
                #[cfg(test)]
                if let Some(plan) = &self.proj {
                    return ProjSlot::project_outer_only(plan, &lrow);
                }
                lrow
            }
            _ => {
                #[cfg(test)]
                if let Some(plan) = &self.proj {
                    return ProjSlot::project_outer_padded(plan, &lrow);
                }
                let mut out = lrow;
                out.extend(null_row(self.right_width));
                out
            }
        }
    }

    /// Format a right-only row directly (for RightSemi/RightAnti joins).
    #[inline]
    fn fast_format_right_only(&self, rrow: Row) -> Row {
        #[cfg(test)]
        if let Some(plan) = &self.proj {
            return ProjSlot::project_inner_only(plan, &rrow);
        }
        rrow
    }

    /// Discard the buffered fast group while preserving its `Vec` allocation.
    fn fast_drop_group(&mut self) {
        if self.fast_track_matched {
            let mut group = std::mem::take(&mut self.fast_group);
            let mut flags = std::mem::take(&mut self.fast_group_matched);
            for (rrow, matched) in group.drain(..).zip(flags.drain(..)) {
                if self.join == JoinType::RightSemi {
                    if matched {
                        self.queue.push_back(self.fast_format_right_only(rrow));
                    }
                } else if !matched {
                    self.fast_emit_unmatched_right(rrow);
                }
            }
            self.fast_group = group;
            self.fast_group_matched = flags;
        } else {
            self.fast_group.clear();
        }
        self.fast_group_valid = false;
    }

    #[inline]
    fn fast_pull_right(&mut self, ex: &mut Executor, fk: FastIntKey) -> Result<Option<(Row, Option<i64>)>> {
        if let Some(r) = self.fast_right_next.take() {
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
                let k = extract_int_key(&row, fk.right_col)?;
                Ok(Some((row, k)))
            }
        }
    }

    /// Advance the right input to match non-NULL left key `lkey`.
    fn fast_load_group(&mut self, ex: &mut Executor, fk: FastIntKey, lkey: i64) -> Result<()> {
        loop {
            ex.tick(&mut self.ticks)?;
            let Some((rrow, rkey)) = self.fast_pull_right(ex, fk)? else {
                return Ok(());
            };
            let Some(rk) = rkey else {
                if fk.nulls_first {
                    // NULL < non-NULL: skip/emit unmatched right NULL and continue.
                    self.fast_emit_unmatched_right(rrow);
                    continue;
                } else {
                    // non-NULL < NULL: hold trailing NULL as lookahead.
                    self.fast_right_next = Some((rrow, None));
                    return Ok(());
                }
            };
            match cmp_i64_dir(lkey, rk, fk.descending) {
                Ordering::Less => {
                    self.fast_right_next = Some((rrow, Some(rk)));
                    return Ok(());
                }
                Ordering::Greater => {
                    self.fast_emit_unmatched_right(rrow);
                }
                Ordering::Equal => {
                    self.fast_group_key = rk;
                    self.fast_group.push(rrow);
                    if self.fast_track_matched {
                        self.fast_group_matched.push(false);
                    }
                    while let Some((nx_row, nx_key)) = self.fast_pull_right(ex, fk)? {
                        if nx_key == Some(rk) {
                            self.fast_group.push(nx_row);
                            if self.fast_track_matched {
                                self.fast_group_matched.push(false);
                            }
                        } else {
                            self.fast_right_next = Some((nx_row, nx_key));
                            break;
                        }
                    }
                    self.fast_group_valid = true;
                    return Ok(());
                }
            }
        }
    }

    /// Streaming execution loop for single-integer-key merge joins (`int2`/`int4`/`int8`).
    fn fast_next(&mut self, ex: &mut Executor, fk: FastIntKey) -> Result<Option<Row>> {
        loop {
            if let Some(r) = self.queue.pop_front() {
                return Ok(Some(r));
            }
            match std::mem::replace(&mut self.fast_state, FastState::NeedLeft) {
                FastState::Done => {
                    self.fast_state = FastState::Done;
                    return Ok(None);
                }
                FastState::Tail => {
                    if self.fast_group_valid {
                        self.fast_drop_group();
                        self.fast_state = FastState::Tail;
                        continue;
                    }
                    if matches!(self.join, JoinType::Right | JoinType::Full | JoinType::RightAnti) {
                        if let Some((rrow, _)) = self.fast_right_next.take() {
                            self.fast_state = FastState::Tail;
                            return Ok(Some(self.fast_format_unmatched_right(rrow)));
                        }
                        if !self.right_eof {
                            match self.right.next(ex)? {
                                Some(rrow) => {
                                    self.fast_state = FastState::Tail;
                                    return Ok(Some(self.fast_format_unmatched_right(rrow)));
                                }
                                None => {
                                    self.right_eof = true;
                                }
                            }
                        }
                    }
                    self.fast_state = FastState::Done;
                    return Ok(None);
                }
                FastState::EmitGroup { mut lrow, mut pos, mut matched } => {
                    let group_len = self.fast_group.len();
                    while pos < group_len {
                        if self.join == JoinType::RightSemi && self.fast_group_matched[pos] {
                            pos += 1;
                            continue;
                        }
                        if self.qual.is_some() {
                            let combined = concat_rows(&lrow, &self.fast_group[pos]);
                            if !eval::eval_opt_qual(ex, &self.qual, &combined)? {
                                self.removed += 1;
                                pos += 1;
                                continue;
                            }
                            matched = true;
                            if self.fast_track_matched {
                                self.fast_group_matched[pos] = true;
                            }
                            let next_pos = pos + 1;
                            match self.join {
                                JoinType::Semi => {
                                    #[cfg(test)]
                                    if let Some(plan) = &self.proj {
                                        return Ok(Some(ProjSlot::project_outer_only(plan, &lrow)));
                                    }
                                    return Ok(Some(lrow));
                                }
                                JoinType::Anti => {
                                    break;
                                }
                                JoinType::RightSemi | JoinType::RightAnti => {
                                    pos = next_pos;
                                    continue;
                                }
                                _ => {
                                    #[cfg(test)]
                                    if let Some(plan) = &self.proj {
                                        let row = ProjSlot::project_match(plan, &lrow, &self.fast_group[pos]);
                                        self.fast_state = FastState::EmitGroup { lrow, pos: next_pos, matched };
                                        return Ok(Some(row));
                                    }
                                    self.fast_state = FastState::EmitGroup { lrow, pos: next_pos, matched };
                                    return Ok(Some(combined));
                                }
                            }
                        } else {
                            matched = true;
                            if self.fast_track_matched {
                                self.fast_group_matched[pos] = true;
                            }
                            let next_pos = pos + 1;
                            match self.join {
                                JoinType::Semi => {
                                    #[cfg(test)]
                                    if let Some(plan) = &self.proj {
                                        return Ok(Some(ProjSlot::project_outer_only(plan, &lrow)));
                                    }
                                    return Ok(Some(lrow));
                                }
                                JoinType::Anti => {
                                    break;
                                }
                                JoinType::RightSemi | JoinType::RightAnti => {
                                    pos = next_pos;
                                    continue;
                                }
                                _ => {
                                    #[cfg(test)]
                                    if let Some(plan) = &self.proj {
                                        let row = ProjSlot::project_match(plan, &lrow, &self.fast_group[pos]);
                                        self.fast_state = FastState::EmitGroup { lrow, pos: next_pos, matched };
                                        return Ok(Some(row));
                                    }
                                    if next_pos == group_len {
                                        lrow.extend_from_slice(&self.fast_group[pos]);
                                        return Ok(Some(lrow));
                                    }
                                    let rrow = &self.fast_group[pos];
                                    let mut row = Vec::with_capacity(lrow.len() + rrow.len());
                                    row.extend_from_slice(&lrow);
                                    row.extend_from_slice(rrow);
                                    self.fast_state = FastState::EmitGroup { lrow, pos: next_pos, matched };
                                    return Ok(Some(row));
                                }
                            }
                        }
                    }
                    if !matched && matches!(self.join, JoinType::Left | JoinType::Full | JoinType::Anti) {
                        return Ok(Some(self.fast_format_unmatched_left(lrow)));
                    }
                }
                FastState::NeedLeft => {
                    ex.tick(&mut self.ticks)?;
                    let Some(lrow) = self.left.next(ex)? else {
                        self.left_eof = true;
                        self.fast_state = FastState::Tail;
                        continue;
                    };
                    let Some(lkey) = extract_int_key(&lrow, fk.left_col)? else {
                        if matches!(self.join, JoinType::Left | JoinType::Full | JoinType::Anti) {
                            return Ok(Some(self.fast_format_unmatched_left(lrow)));
                        }
                        continue;
                    };
                    if self.fast_group_valid {
                        match cmp_i64_dir(lkey, self.fast_group_key, fk.descending) {
                            Ordering::Equal => {
                                self.fast_state = FastState::EmitGroup { lrow, pos: 0, matched: false };
                                continue;
                            }
                            Ordering::Greater => {
                                self.fast_drop_group();
                                self.fast_load_group(ex, fk, lkey)?;
                            }
                            Ordering::Less => {
                                if matches!(self.join, JoinType::Left | JoinType::Full | JoinType::Anti) {
                                    self.queue.push_back(self.fast_format_unmatched_left(lrow));
                                }
                                continue;
                            }
                        }
                    } else {
                        self.fast_load_group(ex, fk, lkey)?;
                    }
                    if self.fast_group_valid && lkey == self.fast_group_key {
                        self.fast_state = FastState::EmitGroup { lrow, pos: 0, matched: false };
                    } else if matches!(self.join, JoinType::Left | JoinType::Full | JoinType::Anti) {
                        self.queue.push_back(self.fast_format_unmatched_left(lrow));
                    }
                }
            }
        }
    }

    /// One unit of progress: consume one left row, or finish.
    fn step(&mut self, ex: &mut Executor) -> Result<()> {
        ex.tick(&mut self.ticks)?;
        if self.const_false_join {
            // Mirror PG `ExecMergeJoin` with `mj_ConstFalseJoin`: probe outer first
            // (`EXEC_MJ_INITIALIZE_OUTER`), then emit all unmatched inner rows (`SKIPINNER_ADVANCE`
            // / `ENDOUTER`), then emit the buffered first outer row and any remaining outer rows
            // (`ENDINNER`). `qual` is never evaluated, so `removed` stays 0.
            if !self.const_false_started {
                self.const_false_started = true;
                match self.left.next(ex)? {
                    Some(row) => self.const_false_left = Some(row),
                    None => self.left_eof = true,
                }
                return Ok(());
            }
            if !self.right_eof {
                if let Some(r) = self.pull_right(ex)? {
                    self.emit_unmatched_right(r);
                }
                return Ok(());
            }
            if let Some(lrow) = self.const_false_left.take() {
                let mut out = lrow;
                out.extend(null_row(self.right_width));
                self.queue.push_back(out);
                return Ok(());
            }
            if self.left_eof {
                self.done = true;
                return Ok(());
            }
            match self.left.next(ex)? {
                Some(lrow) => {
                    let mut out = lrow;
                    out.extend(null_row(self.right_width));
                    self.queue.push_back(out);
                }
                None => {
                    self.left_eof = true;
                    self.done = true;
                }
            }
            return Ok(());
        }
        if self.left_eof {
            return self.finish(ex);
        }
        match self.left.next(ex)? {
            None => {
                self.left_eof = true;
                Ok(())
            }
            Some(row) => {
                let (keys, null_key) = eval_keys(ex, &self.left_keys, &row)?;
                self.process_left(ex, row, keys, null_key)
            }
        }
    }
}

impl RowSource for MergeJoinOp {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if let Some(fk) = self.fast_int {
            return self.fast_next(ex, fk);
        }
        loop {
            if let Some(r) = self.queue.pop_front() {
                return Ok(Some(r));
            }
            if self.done {
                return Ok(None);
            }
            self.step(ex)?;
        }
    }

    fn scan_counters(&self) -> ScanCounters {
        ScanCounters { removed_by_join_filter: self.qual.as_ref().map(|_| self.removed), ..ScanCounters::default() }
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        self.left.rescan(ex, params)?;
        self.right.rescan(ex, params)?;
        self.fast_group.clear();
        self.fast_group_matched.clear();
        self.fast_group_valid = false;
        self.fast_right_next = None;
        self.fast_state = FastState::NeedLeft;
        self.group.clear();
        self.group_keys.clear();
        self.group_valid = false;
        self.right_next = None;
        self.right_eof = false;
        self.left_eof = false;
        self.const_false_started = false;
        self.const_false_left = None;
        self.done = false;
        self.queue.clear();
        Ok(())
    }
}

pub fn build_merge_join(node: &PlanNode, n: &MergeJoinNode, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let _ = node;
    if n.left_keys.len() != n.right_keys.len() {
        return Err(PgError::internal("merge join key counts differ"));
    }
    for (l, r) in n.left_keys.iter().zip(n.right_keys.iter()) {
        if join_key_type(l.expr.ty, r.expr.ty).is_none() {
            return Err(PgError::internal("merge join key types differ"));
        }
    }
    let left = b.child(&n.left)?;
    let right = b.rewound_child(&n.right)?;
    let const_false_join = n.join_type == JoinType::Full
        && n.left_keys.is_empty()
        && n.right_keys.is_empty()
        && n.qual.as_ref().is_some_and(is_const_false_qual);
    let fast_int = FastIntKey::compile(&n.left_keys, &n.right_keys);
    let fast_track_matched = matches!(n.join_type, JoinType::Right | JoinType::Full | JoinType::RightSemi | JoinType::RightAnti);
    Ok(Box::new(MergeJoinOp {
        join: n.join_type,
        left,
        right,
        left_keys: n.left_keys.clone(),
        right_keys: n.right_keys.clone(),
        qual: n.qual.clone(),
        const_false_join,
        const_false_started: false,
        const_false_left: None,
        left_width: n.left.width(),
        right_width: n.right.width(),
        #[cfg(test)]
        proj: None,
        fast_int,
        fast_track_matched,
        fast_group: Vec::new(),
        fast_group_matched: Vec::new(),
        fast_group_key: 0,
        fast_group_valid: false,
        fast_right_next: None,
        fast_state: FastState::NeedLeft,
        group: Vec::new(),
        group_keys: Vec::new(),
        group_valid: false,
        right_next: None,
        right_eof: false,
        left_eof: false,
        done: false,
        queue: VecDeque::new(),
        ticks: 0,
        removed: 0,
    }))
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use pgarbor_types::context::IoConfig;
    use pgarbor_types::TypeId;

    use super::*;
    use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;
    use crate::runtime::Runtime;

    struct VecSource {
        rows: Vec<Row>,
        pos: usize,
    }

    impl RowSource for VecSource {
        fn next(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
            match self.rows.get(self.pos) {
                Some(r) => {
                    self.pos += 1;
                    Ok(Some(r.clone()))
                }
                None => Ok(None),
            }
        }
        fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
            self.pos = 0;
            Ok(())
        }
    }

    fn src(rows: Vec<Row>) -> Box<dyn RowSource> {
        Box::new(VecSource { rows, pos: 0 })
    }

    fn int_row(k: Option<i32>, payload: i32) -> Row {
        vec![k.map_or(Datum::Null, Datum::Int4), Datum::Int4(payload)]
    }

    fn flag_row(k: Option<i32>, flag: bool) -> Row {
        vec![k.map_or(Datum::Null, Datum::Int4), Datum::Bool(flag)]
    }

    fn with_executor<T>(f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
        let mut txn = MemTxn::new();
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let guc = NoGuc;
        let services = NoServices;
        let rng = Cell::new(1u128);
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);
        f(&mut ex)
    }

    fn merge_op(join: JoinType, left: Vec<Row>, right: Vec<Row>, qual: Option<BoundExpr>) -> MergeJoinOp {
        let key = || vec![MergeKey { expr: BoundExpr::input_ref(0, TypeId::INT4), descending: false, nulls_first: false }];
        let lk = key();
        let rk = key();
        let fast_int = FastIntKey::compile(&lk, &rk);
        MergeJoinOp {
            join,
            left: src(left),
            right: src(right),
            left_keys: lk,
            right_keys: rk,
            qual,
            const_false_join: false,
            const_false_started: false,
            const_false_left: None,
            left_width: 2,
            right_width: 2,
            proj: None,
            fast_int,
            fast_track_matched: matches!(join, JoinType::Right | JoinType::Full | JoinType::RightSemi | JoinType::RightAnti),
            fast_group: Vec::new(),
            fast_group_matched: Vec::new(),
            fast_group_key: 0,
            fast_group_valid: false,
            fast_right_next: None,
            fast_state: FastState::NeedLeft,
            group: Vec::new(),
            group_keys: Vec::new(),
            group_valid: false,
            right_next: None,
            right_eof: false,
            left_eof: false,
            done: false,
            queue: VecDeque::new(),
            ticks: 0,
            removed: 0,
        }
    }

    fn drain(op: &mut MergeJoinOp, ex: &mut Executor) -> Result<Vec<Row>> {
        let mut out = Vec::new();
        while let Some(r) = op.next(ex)? {
            out.push(r);
        }
        Ok(out)
    }

    #[test]
    fn concat_and_null_padding() {
        let r = concat_rows(&[Datum::Int4(1)], &[Datum::Null, Datum::Int4(2)]);
        assert_eq!(r, vec![Datum::Int4(1), Datum::Null, Datum::Int4(2)]);
        assert_eq!(null_row(2), vec![Datum::Null, Datum::Null]);
        assert!(null_row(0).is_empty());
    }

    #[test]
    fn right_anti_emits_unmatched_right_including_null_keys() -> Result<()> {
        let left = vec![int_row(Some(1), 10), int_row(Some(2), 11), int_row(None, 12)];
        let right = vec![int_row(Some(1), 20), int_row(Some(1), 21), int_row(Some(3), 22), int_row(Some(4), 23), int_row(None, 24)];
        let mut op = merge_op(JoinType::RightAnti, left, right, None);
        let got = with_executor(|ex| drain(&mut op, ex))?;
        assert_eq!(got, vec![int_row(Some(3), 22), int_row(Some(4), 23), int_row(None, 24)]);
        Ok(())
    }

    #[test]
    fn right_anti_residual_qual_and_edges() -> Result<()> {
        let qual = Some(BoundExpr::input_ref(1, TypeId::BOOL));
        let mut op = merge_op(
            JoinType::RightAnti,
            vec![flag_row(Some(1), false), flag_row(Some(1), false)],
            vec![flag_row(Some(1), true), flag_row(Some(1), false)],
            qual.clone(),
        );
        assert_eq!(with_executor(|ex| drain(&mut op, ex))?, vec![flag_row(Some(1), true), flag_row(Some(1), false)]);

        let mut op = merge_op(
            JoinType::RightAnti,
            vec![flag_row(Some(1), false), flag_row(Some(1), true)],
            vec![flag_row(Some(1), true), flag_row(Some(2), false)],
            qual,
        );
        assert_eq!(with_executor(|ex| drain(&mut op, ex))?, vec![flag_row(Some(2), false)]);

        let mut empty_left = merge_op(JoinType::RightAnti, Vec::new(), vec![int_row(Some(1), 20), int_row(None, 21)], None);
        assert_eq!(with_executor(|ex| drain(&mut empty_left, ex))?, vec![int_row(Some(1), 20), int_row(None, 21)]);

        let mut empty_right = merge_op(JoinType::RightAnti, vec![int_row(Some(1), 10)], Vec::new(), None);
        assert_eq!(with_executor(|ex| drain(&mut empty_right, ex))?, Vec::<Row>::new());

        let mut rescan_op = merge_op(
            JoinType::RightAnti,
            vec![int_row(Some(1), 10)],
            vec![int_row(Some(1), 20), int_row(Some(2), 21), int_row(None, 22)],
            None,
        );
        with_executor(|ex| {
            let first = drain(&mut rescan_op, ex)?;
            rescan_op.rescan(ex, &[])?;
            let second = drain(&mut rescan_op, ex)?;
            assert_eq!(first, second);
            assert_eq!(first, vec![int_row(Some(2), 21), int_row(None, 22)]);
            Ok(())
        })
    }

    fn const_false_op(left: Vec<Row>, right: Vec<Row>, qual: BoundExpr) -> MergeJoinOp {
        let const_false_join = is_const_false_qual(&qual);
        MergeJoinOp {
            join: JoinType::Full,
            left: src(left),
            right: src(right),
            left_keys: Vec::new(),
            right_keys: Vec::new(),
            qual: Some(qual),
            const_false_join,
            const_false_started: false,
            const_false_left: None,
            left_width: 2,
            right_width: 2,
            proj: None,
            fast_int: None,
            fast_track_matched: true,
            fast_group: Vec::new(),
            fast_group_matched: Vec::new(),
            fast_group_key: 0,
            fast_group_valid: false,
            fast_right_next: None,
            fast_state: FastState::NeedLeft,
            group: Vec::new(),
            group_keys: Vec::new(),
            group_valid: false,
            right_next: None,
            right_eof: false,
            left_eof: false,
            done: false,
            queue: VecDeque::new(),
            ticks: 0,
            removed: 0,
        }
    }

    #[test]
    fn const_false_full_join_emits_right_before_left_with_zero_removed() -> Result<()> {
        use pgarbor_sql::ir::BoolExpr;

        let left = vec![int_row(Some(1), 10), int_row(Some(2), 20)];
        let right = vec![int_row(Some(100), 1), int_row(Some(200), 2)];
        let expected = vec![
            vec![Datum::Null, Datum::Null, Datum::Int4(100), Datum::Int4(1)],
            vec![Datum::Null, Datum::Null, Datum::Int4(200), Datum::Int4(2)],
            vec![Datum::Int4(1), Datum::Int4(10), Datum::Null, Datum::Null],
            vec![Datum::Int4(2), Datum::Int4(20), Datum::Null, Datum::Null],
        ];
        let and_false = BoundExpr::new(
            ExprKind::Bool(Box::new(BoolExpr {
                op: BoolOp::And,
                args: vec![BoundExpr::bool_const(true), BoundExpr::bool_const(false)],
            })),
            TypeId::BOOL,
        );
        for qual in [BoundExpr::bool_const(false), BoundExpr::constant(Datum::Null, TypeId::BOOL), and_false] {
            let mut op = const_false_op(left.clone(), right.clone(), qual);
            assert!(op.const_false_join);
            let got = with_executor(|ex| drain(&mut op, ex))?;
            assert_eq!(got, expected);
            assert_eq!(op.scan_counters().removed_by_join_filter, Some(0));
        }

        // Empty outer still emits all inner rows.
        let mut empty_left = const_false_op(Vec::new(), right.clone(), BoundExpr::bool_const(false));
        assert_eq!(
            with_executor(|ex| drain(&mut empty_left, ex))?,
            vec![
                vec![Datum::Null, Datum::Null, Datum::Int4(100), Datum::Int4(1)],
                vec![Datum::Null, Datum::Null, Datum::Int4(200), Datum::Int4(2)],
            ]
        );
        assert_eq!(empty_left.scan_counters().removed_by_join_filter, Some(0));

        // Empty inner still emits all outer rows.
        let mut empty_right = const_false_op(left.clone(), Vec::new(), BoundExpr::bool_const(false));
        assert_eq!(
            with_executor(|ex| drain(&mut empty_right, ex))?,
            vec![
                vec![Datum::Int4(1), Datum::Int4(10), Datum::Null, Datum::Null],
                vec![Datum::Int4(2), Datum::Int4(20), Datum::Null, Datum::Null],
            ]
        );

        // Both empty and rescan.
        let mut both_empty = const_false_op(Vec::new(), Vec::new(), BoundExpr::bool_const(false));
        assert_eq!(with_executor(|ex| drain(&mut both_empty, ex))?, Vec::<Row>::new());

        let mut rescan_op = const_false_op(left, right, BoundExpr::bool_const(false));
        with_executor(|ex| {
            let first = drain(&mut rescan_op, ex)?;
            rescan_op.rescan(ex, &[])?;
            let second = drain(&mut rescan_op, ex)?;
            assert_eq!(first, expected);
            assert_eq!(second, expected);
            assert_eq!(rescan_op.scan_counters().removed_by_join_filter, Some(0));
            Ok(())
        })
    }

    #[test]
    fn right_outer_join_emits_nulls_last_after_matched_group() -> Result<()> {
        // Mirrors join.sql `J1_TBL RIGHT OUTER JOIN J2_TBL USING (i)` (ASC NULLS LAST):
        // trailing NULL right keys must not be emitted while collecting the equal group for key 5.
        let left = vec![
            int_row(Some(0), 0),
            int_row(Some(1), 4),
            int_row(Some(2), 3),
            int_row(Some(3), 2),
            int_row(Some(5), 0),
            int_row(None, 0),
        ];
        let right = vec![
            int_row(Some(1), -1),
            int_row(Some(2), 2),
            int_row(Some(2), 4),
            int_row(Some(3), -3),
            int_row(Some(5), -5),
            int_row(Some(5), -5),
            int_row(None, 100),
            int_row(None, 200),
        ];
        let mut op = merge_op(JoinType::Right, left, right, None);
        let got = with_executor(|ex| drain(&mut op, ex))?;
        let keys: Vec<(Option<i32>, Option<i32>)> = got
            .iter()
            .map(|r| {
                let l = match r[0] { Datum::Int4(v) => Some(v), _ => None };
                let rk = match r[2] { Datum::Int4(v) => Some(v), _ => None };
                (l, rk)
            })
            .collect();
        assert_eq!(
            keys,
            vec![
                (Some(1), Some(1)),
                (Some(2), Some(2)),
                (Some(2), Some(2)),
                (Some(3), Some(3)),
                (Some(5), Some(5)),
                (Some(5), Some(5)),
                (None, None),
                (None, None),
            ]
        );
        // Full join with NULLS LAST also emits unmatched left rows (6) before trailing right NULLs.
        let mut full_op = merge_op(
            JoinType::Full,
            vec![int_row(Some(5), 1), int_row(Some(6), 2), int_row(None, 3)],
            vec![int_row(Some(5), 10), int_row(None, 20)],
            None,
        );
        let full_got = with_executor(|ex| drain(&mut full_op, ex))?;
        assert_eq!(
            full_got,
            vec![
                vec![Datum::Int4(5), Datum::Int4(1), Datum::Int4(5), Datum::Int4(10)],
                vec![Datum::Int4(6), Datum::Int4(2), Datum::Null, Datum::Null],
                vec![Datum::Null, Datum::Int4(3), Datum::Null, Datum::Null],
                vec![Datum::Null, Datum::Null, Datum::Null, Datum::Int4(20)],
            ]
        );
        // With NULLS FIRST, leading right NULLs are emitted before matched non-NULL keys.
        let nf_key = || vec![MergeKey { expr: BoundExpr::input_ref(0, TypeId::INT4), descending: false, nulls_first: true }];
        let nf_lk = nf_key();
        let nf_rk = nf_key();
        let nf_fast = FastIntKey::compile(&nf_lk, &nf_rk);
        let mut nf_op = MergeJoinOp {
            join: JoinType::Right,
            left: src(vec![int_row(Some(1), 1)]),
            right: src(vec![int_row(None, 99), int_row(Some(1), 10)]),
            left_keys: nf_lk,
            right_keys: nf_rk,
            qual: None,
            const_false_join: false,
            const_false_started: false,
            const_false_left: None,
            left_width: 2,
            right_width: 2,
            proj: None,
            fast_int: nf_fast,
            fast_track_matched: true,
            fast_group: Vec::new(),
            fast_group_matched: Vec::new(),
            fast_group_key: 0,
            fast_group_valid: false,
            fast_right_next: None,
            fast_state: FastState::NeedLeft,
            group: Vec::new(),
            group_keys: Vec::new(),
            group_valid: false,
            right_next: None,
            right_eof: false,
            left_eof: false,
            done: false,
            queue: VecDeque::new(),
            ticks: 0,
            removed: 0,
        };
        let nf_got = with_executor(|ex| drain(&mut nf_op, ex))?;
        assert_eq!(
            nf_got,
            vec![
                vec![Datum::Null, Datum::Null, Datum::Null, Datum::Int4(99)],
                vec![Datum::Int4(1), Datum::Int4(1), Datum::Int4(1), Datum::Int4(10)],
            ]
        );
        Ok(())
    }

    fn custom_merge_op(
        join: JoinType,
        left: Vec<Row>,
        right: Vec<Row>,
        l_ty: TypeId,
        r_ty: TypeId,
        descending: bool,
        nulls_first: bool,
        qual: Option<BoundExpr>,
        use_fast: bool,
        proj: Option<Vec<ProjSlot>>,
    ) -> MergeJoinOp {
        let lk = vec![MergeKey { expr: BoundExpr::input_ref(0, l_ty), descending, nulls_first }];
        let rk = vec![MergeKey { expr: BoundExpr::input_ref(0, r_ty), descending, nulls_first }];
        let fast_int = if use_fast { FastIntKey::compile(&lk, &rk) } else { None };
        MergeJoinOp {
            join,
            left: src(left),
            right: src(right),
            left_keys: lk,
            right_keys: rk,
            qual,
            const_false_join: false,
            const_false_started: false,
            const_false_left: None,
            left_width: 2,
            right_width: 2,
            proj,
            fast_int,
            fast_track_matched: matches!(join, JoinType::Right | JoinType::Full | JoinType::RightSemi | JoinType::RightAnti),
            fast_group: Vec::new(),
            fast_group_matched: Vec::new(),
            fast_group_key: 0,
            fast_group_valid: false,
            fast_right_next: None,
            fast_state: FastState::NeedLeft,
            group: Vec::new(),
            group_keys: Vec::new(),
            group_valid: false,
            right_next: None,
            right_eof: false,
            left_eof: false,
            done: false,
            queue: VecDeque::new(),
            ticks: 0,
            removed: 0,
        }
    }

    fn sort_key_rows(mut rows: Vec<Row>, descending: bool, nulls_first: bool) -> Vec<Row> {
        rows.sort_by(|a, b| {
            let ka = match a[0] {
                Datum::Null => None,
                Datum::Int2(v) => Some(i64::from(v)),
                Datum::Int4(v) => Some(i64::from(v)),
                Datum::Int8(v) => Some(v),
                _ => None,
            };
            let kb = match b[0] {
                Datum::Null => None,
                Datum::Int2(v) => Some(i64::from(v)),
                Datum::Int4(v) => Some(i64::from(v)),
                Datum::Int8(v) => Some(v),
                _ => None,
            };
            match (ka, kb) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => if nulls_first { Ordering::Less } else { Ordering::Greater },
                (Some(_), None) => if nulls_first { Ordering::Greater } else { Ordering::Less },
                (Some(x), Some(y)) => {
                    let o = x.cmp(&y);
                    if descending { o.reverse() } else { o }
                }
            }
        });
        rows
    }

    #[test]
    fn fast_int_merge_matches_reference_all_joins_directions_and_nulls() -> Result<()> {
        let base_left = vec![
            flag_row(None, true),
            flag_row(Some(0), false),
            flag_row(Some(1), true),
            flag_row(Some(1), false),
            flag_row(Some(2), false),
            flag_row(Some(4), true),
            flag_row(Some(4), true),
            flag_row(Some(6), false),
            flag_row(None, false),
        ];
        let base_right = vec![
            flag_row(None, false),
            flag_row(Some(-1), true),
            flag_row(Some(1), true),
            flag_row(Some(1), false),
            flag_row(Some(2), false),
            flag_row(Some(3), true),
            flag_row(Some(4), true),
            flag_row(Some(4), false),
            flag_row(Some(5), true),
            flag_row(None, true),
        ];
        let join_types = [
            JoinType::Inner,
            JoinType::Left,
            JoinType::Right,
            JoinType::Full,
            JoinType::Semi,
            JoinType::Anti,
            JoinType::RightAnti,
        ];
        // Residual qual checks right.flag (slot 3).
        let qual_opts = [None, Some(BoundExpr::input_ref(3, TypeId::BOOL))];

        with_executor(|ex| {
            for &jt in &join_types {
                for desc in [false, true] {
                    for nf in [false, true] {
                        let left = sort_key_rows(base_left.clone(), desc, nf);
                        let right = sort_key_rows(base_right.clone(), desc, nf);
                        for qual in &qual_opts {
                            let mut ref_op = custom_merge_op(
                                jt, left.clone(), right.clone(), TypeId::INT4, TypeId::INT4, desc, nf, qual.clone(), false, None,
                            );
                            let mut fast_op = custom_merge_op(
                                jt, left.clone(), right.clone(), TypeId::INT4, TypeId::INT4, desc, nf, qual.clone(), true, None,
                            );
                            assert!(fast_op.fast_int.is_some());
                            let want = drain(&mut ref_op, ex)?;
                            let got = drain(&mut fast_op, ex)?;
                            assert_eq!(got, want, "mismatch jt={jt:?} desc={desc} nf={nf} qual={}", qual.is_some());
                            assert_eq!(
                                fast_op.scan_counters().removed_by_join_filter,
                                ref_op.scan_counters().removed_by_join_filter,
                                "removed mismatch jt={jt:?} desc={desc} nf={nf}"
                            );
                        }
                    }
                }
            }
            // Edge cases: empty left, empty right, both empty.
            for (l, r) in [
                (Vec::new(), sort_key_rows(base_right.clone(), false, false)),
                (sort_key_rows(base_left.clone(), false, false), Vec::new()),
                (Vec::new(), Vec::new()),
            ] {
                for &jt in &join_types {
                    let mut ref_op = custom_merge_op(jt, l.clone(), r.clone(), TypeId::INT4, TypeId::INT4, false, false, None, false, None);
                    let mut fast_op = custom_merge_op(jt, l.clone(), r.clone(), TypeId::INT4, TypeId::INT4, false, false, None, true, None);
                    assert_eq!(drain(&mut fast_op, ex)?, drain(&mut ref_op, ex)?, "empty edge jt={jt:?}");
                }
            }
            Ok(())
        })
    }

    #[test]
    fn fast_int_merge_cross_type_int2_int4_int8_and_rescan() -> Result<()> {
        let l_int2 = vec![
            vec![Datum::Int2(-5), Datum::Int4(1)],
            vec![Datum::Int2(1), Datum::Int4(2)],
            vec![Datum::Int2(1), Datum::Int4(3)],
            vec![Datum::Null, Datum::Int4(4)],
        ];
        let r_int8 = vec![
            vec![Datum::Int8(i64::MIN), Datum::Int4(10)],
            vec![Datum::Int8(-5), Datum::Int4(11)],
            vec![Datum::Int8(1), Datum::Int4(12)],
            vec![Datum::Int8(1), Datum::Int4(13)],
            vec![Datum::Int8(i64::MAX), Datum::Int4(14)],
            vec![Datum::Null, Datum::Int4(15)],
        ];
        with_executor(|ex| {
            let mut ref_op = custom_merge_op(
                JoinType::Full, l_int2.clone(), r_int8.clone(), TypeId::INT2, TypeId::INT8, false, false, None, false, None,
            );
            let mut fast_op = custom_merge_op(
                JoinType::Full, l_int2, r_int8, TypeId::INT2, TypeId::INT8, false, false, None, true, None,
            );
            let want = drain(&mut ref_op, ex)?;
            let got1 = drain(&mut fast_op, ex)?;
            fast_op.rescan(ex, &[])?;
            let got2 = drain(&mut fast_op, ex)?;
            assert_eq!(got1, want);
            assert_eq!(got2, want);
            Ok(())
        })
    }

    #[test]
    fn fast_int_merge_direct_projection_all_join_types() -> Result<()> {
        let left = vec![int_row(Some(1), 10), int_row(Some(1), 11), int_row(Some(3), 12), int_row(None, 13)];
        let right = vec![int_row(Some(1), 20), int_row(Some(1), 21), int_row(Some(2), 22), int_row(None, 23)];
        let proj_both = ProjSlot::compile(
            &[BoundExpr::input_ref(3, TypeId::INT4), BoundExpr::input_ref(1, TypeId::INT4)],
            2,
            2,
        )
        .expect("proj_both");
        assert_eq!(proj_both, vec![ProjSlot::FromInner(1), ProjSlot::FromOuter(1)]);
        assert!(ProjSlot::compile(&[BoundExpr::input_ref(4, TypeId::INT4)], 2, 2).is_none());
        assert!(ProjSlot::compile(&[BoundExpr::bool_const(true)], 2, 2).is_none());

        with_executor(|ex| {
            for jt in [JoinType::Inner, JoinType::Left, JoinType::Right, JoinType::Full] {
                let mut ref_op = custom_merge_op(jt, left.clone(), right.clone(), TypeId::INT4, TypeId::INT4, false, false, None, false, None);
                let want: Vec<Row> = drain(&mut ref_op, ex)?.into_iter().map(|r| vec![r[3].clone(), r[1].clone()]).collect();
                let mut fast_op = custom_merge_op(
                    jt, left.clone(), right.clone(), TypeId::INT4, TypeId::INT4, false, false, None, true, Some(proj_both.clone()),
                );
                assert_eq!(drain(&mut fast_op, ex)?, want, "proj mismatch {jt:?}");
            }
            let proj_outer = ProjSlot::compile(&[BoundExpr::input_ref(1, TypeId::INT4)], 2, 2).expect("proj_outer");
            for jt in [JoinType::Semi, JoinType::Anti] {
                let mut ref_op = custom_merge_op(jt, left.clone(), right.clone(), TypeId::INT4, TypeId::INT4, false, false, None, false, None);
                let want: Vec<Row> = drain(&mut ref_op, ex)?.into_iter().map(|r| vec![r[1].clone()]).collect();
                let mut fast_op = custom_merge_op(
                    jt, left.clone(), right.clone(), TypeId::INT4, TypeId::INT4, false, false, None, true, Some(proj_outer.clone()),
                );
                assert_eq!(drain(&mut fast_op, ex)?, want, "proj mismatch {jt:?}");
            }
            let proj_inner = ProjSlot::compile(&[BoundExpr::input_ref(3, TypeId::INT4)], 2, 2).expect("proj_inner");
            let mut ref_ra = custom_merge_op(
                JoinType::RightAnti, left.clone(), right.clone(), TypeId::INT4, TypeId::INT4, false, false, None, false, None,
            );
            let want_ra: Vec<Row> = drain(&mut ref_ra, ex)?.into_iter().map(|r| vec![r[1].clone()]).collect();
            let mut fast_ra = custom_merge_op(
                JoinType::RightAnti, left, right, TypeId::INT4, TypeId::INT4, false, false, None, true, Some(proj_inner),
            );
            assert_eq!(drain(&mut fast_ra, ex)?, want_ra, "proj mismatch RightAnti");
            Ok(())
        })
    }

    #[test]
    fn right_semi_merge_join_fast_and_general_paths() -> Result<()> {
        // Unmatched left, unmatched right, duplicate keys, NULL keys, and trailing right rows.
        let left = vec![
            int_row(Some(1), 10),
            int_row(Some(1), 11),
            int_row(Some(3), 12),
            int_row(Some(5), 13),
            int_row(None, 14),
        ];
        let right = vec![
            int_row(Some(0), 100),
            int_row(Some(1), 101),
            int_row(Some(1), 102),
            int_row(Some(2), 103),
            int_row(Some(5), 104),
            int_row(Some(6), 105),
            int_row(None, 106),
        ];
        let want = vec![int_row(Some(1), 101), int_row(Some(1), 102), int_row(Some(5), 104)];
        with_executor(|ex| {
            let mut fast_op = custom_merge_op(
                JoinType::RightSemi, left.clone(), right.clone(), TypeId::INT4, TypeId::INT4, false, false, None, true, None,
            );
            let mut gen_op = custom_merge_op(
                JoinType::RightSemi, left.clone(), right.clone(), TypeId::INT4, TypeId::INT4, false, false, None, false, None,
            );
            assert_eq!(drain(&mut fast_op, ex)?, want);
            assert_eq!(drain(&mut gen_op, ex)?, want);
            fast_op.rescan(ex, &[])?;
            assert_eq!(drain(&mut fast_op, ex)?, want);

            // Residual qual: keep right row iff at least one matching left row has both flags true.
            // (1, true) matches (1, true) and (1, false) -> only right (1, true) matches;
            // (2, true) matches (2, false) -> dropped.
            let qual = BoundExpr::new(
                ExprKind::Bool(Box::new(pgarbor_sql::ir::BoolExpr {
                    op: BoolOp::And,
                    args: vec![
                        BoundExpr::input_ref(1, TypeId::BOOL),
                        BoundExpr::input_ref(3, TypeId::BOOL),
                    ],
                })),
                TypeId::BOOL,
            );
            let q_left = vec![flag_row(Some(1), false), flag_row(Some(1), true), flag_row(Some(2), true)];
            let q_right = vec![flag_row(Some(1), false), flag_row(Some(1), true), flag_row(Some(1), true), flag_row(Some(2), false)];
            let want_q = vec![flag_row(Some(1), true), flag_row(Some(1), true)];
            let mut fast_q = custom_merge_op(
                JoinType::RightSemi, q_left.clone(), q_right.clone(), TypeId::INT4, TypeId::INT4, false, false, Some(qual.clone()), true, None,
            );
            let mut gen_q = custom_merge_op(
                JoinType::RightSemi, q_left, q_right, TypeId::INT4, TypeId::INT4, false, false, Some(qual), false, None,
            );
            assert_eq!(drain(&mut fast_q, ex)?, want_q);
            assert_eq!(drain(&mut gen_q, ex)?, want_q);

            // Direct projection for RightSemi emits projected inner row only.
            let proj_inner = ProjSlot::compile(&[BoundExpr::input_ref(3, TypeId::INT4)], 2, 2).expect("proj_inner");
            let mut fast_p = custom_merge_op(
                JoinType::RightSemi, left, right, TypeId::INT4, TypeId::INT4, false, false, None, true, Some(proj_inner),
            );
            assert_eq!(
                drain(&mut fast_p, ex)?,
                vec![vec![Datum::Int4(101)], vec![Datum::Int4(102)], vec![Datum::Int4(104)]]
            );

            // Empty-left, empty-right, and both-empty edge cases for fast and general paths.
            let sample = vec![int_row(Some(1), 10), int_row(Some(2), 20)];
            for (l, r) in [
                (Vec::new(), sample.clone()),
                (sample, Vec::new()),
                (Vec::new(), Vec::new()),
            ] {
                let mut f = custom_merge_op(
                    JoinType::RightSemi, l.clone(), r.clone(), TypeId::INT4, TypeId::INT4, false, false, None, true, None,
                );
                let mut g = custom_merge_op(
                    JoinType::RightSemi, l, r, TypeId::INT4, TypeId::INT4, false, false, None, false, None,
                );
                assert!(drain(&mut f, ex)?.is_empty());
                assert!(drain(&mut g, ex)?.is_empty());
            }
            Ok(())
        })
    }

    #[test]
    fn fast_int_key_rejects_ineligible_configs() {
        let mk = |col, ty, desc, nf| MergeKey { expr: BoundExpr::input_ref(col, ty), descending: desc, nulls_first: nf };
        assert!(FastIntKey::compile(&[mk(0, TypeId::INT4, false, false)], &[mk(0, TypeId::INT4, true, false)]).is_none());
        assert!(FastIntKey::compile(&[mk(0, TypeId::INT4, false, false)], &[mk(0, TypeId::INT4, false, true)]).is_none());
        assert!(FastIntKey::compile(&[mk(0, TypeId::FLOAT8, false, false)], &[mk(0, TypeId::FLOAT8, false, false)]).is_none());
        assert!(FastIntKey::compile(&[mk(0, TypeId::TEXT, false, false)], &[mk(0, TypeId::TEXT, false, false)]).is_none());
        assert!(FastIntKey::compile(
            &[mk(0, TypeId::INT4, false, false), mk(1, TypeId::INT4, false, false)],
            &[mk(0, TypeId::INT4, false, false), mk(1, TypeId::INT4, false, false)],
        ).is_none());
        assert!(FastIntKey::compile(&[mk(0, TypeId::INT2, true, true)], &[mk(1, TypeId::INT8, true, true)]).is_some());
    }
}
