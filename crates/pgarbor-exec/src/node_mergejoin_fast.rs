//! Single-integer-key fast path, `RowSource` impl, and builder for `MergeJoinOp`.
use std::cmp::Ordering;
use std::collections::VecDeque;

use pgarbor_common::{PgError, Result};
use pgarbor_plan::explain_fmt::ScanCounters;
use pgarbor_plan::plan::{JoinType, MergeJoinNode, PlanNode};
use pgarbor_types::join_key::join_key_type;
use pgarbor_types::Datum;

use crate::build::BuildCtx;
use crate::eval;
use crate::runtime::{Executor, Row, RowSource};

use super::{
    cmp_i64_dir, concat_rows, eval_keys, extract_int_key, is_const_false_qual, null_row,
    FastIntKey, FastState, MergeJoinOp,
};
#[cfg(test)]
use super::ProjSlot;

impl MergeJoinOp {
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
