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
//!   `Anti` (left rows without any qualifying right row). A left row whose group matches by key but
//!   whose residual `qual` fails for every right row counts as unmatched.
//! * Output `left ++ right` (Semi/Anti: left only). Emit lazily, one row per `next`.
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
use pgarbor_types::Datum;

use crate::build::BuildCtx;
use crate::eval;
use crate::runtime::{Executor, Row, RowSource};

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

    /// Discard the buffered group, emitting its unmatched rows for Right/Full joins.
    fn drop_group(&mut self) {
        let group = std::mem::take(&mut self.group);
        for e in group {
            if !e.matched {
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
                    loop {
                        let nx = match self.pull_right(ex)? {
                            Some(x) => x,
                            None => break,
                        };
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
                JoinType::RightAnti => {
                    // Keep scanning the group so every matching right row is marked matched.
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
    if n.join_type == JoinType::RightSemi {
        return Err(PgError::unimplemented("EXE-18", "merge right semi join"));
    }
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
        MergeJoinOp {
            join,
            left: src(left),
            right: src(right),
            left_keys: key(),
            right_keys: key(),
            qual,
            const_false_join: false,
            const_false_started: false,
            const_false_left: None,
            left_width: 2,
            right_width: 2,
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
        let mut nf_op = MergeJoinOp {
            join: JoinType::Right,
            left: src(vec![int_row(Some(1), 1)]),
            right: src(vec![int_row(None, 99), int_row(Some(1), 10)]),
            left_keys: nf_key(),
            right_keys: nf_key(),
            qual: None,
            const_false_join: false,
            const_false_started: false,
            const_false_left: None,
            left_width: 2,
            right_width: 2,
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
}
