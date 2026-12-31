//! Hash join probe side, batch advancement, `RowSource` implementation, and row helpers.
use pgarbor_common::{PgError, Result};
use pgarbor_plan::explain_fmt::ScanCounters;
use pgarbor_plan::plan::JoinType;
#[cfg(test)]
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::Datum;

use super::{HashJoinOp, TableData, NO_NEXT};
use crate::eval::eval_opt_qual;
use crate::runtime::{Executor, Row, RowSource};

#[path = "node_hashjoin_batch.rs"]
mod batch;

/// The outer row currently being probed.
pub(super) struct Probe {
    row: Row,
    /// Key bytes of the outer row; `None` when a key value is NULL (or using `int_cand`).
    key: Option<Vec<u8>>,
    /// Next position in the candidate bucket (`TableData::Local` / `Shared`).
    next_cand: usize,
    /// Next entry index in the intrusive chain (`TableData::LocalInt`); `NO_NEXT` when exhausted.
    int_cand: usize,
    /// Some candidate satisfied the residual qual.
    matched: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Phase {
    /// Keyless FULL JOIN with constant-false/null qual: emit unmatched inner rows before outer rows,
    /// matching PG 18.7 `Merge Full Join` (`mj_ConstFalseJoin`).
    InnerFirst,
    /// Pull outer rows and probe them.
    Probe,
    /// Outer side exhausted: emit never-matched inner rows (Right/Full).
    Tail,
    /// Exhausted; every further call returns `None`.
    Done,
}

/// Pre-computed direct output slot descriptor so `HashJoin` can emit a final projected row
/// without allocating an intermediate `outer ++ inner` row.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ProjSlot {
    FromOuter(usize),
    FromInner(usize),
}

#[cfg(test)]
impl ProjSlot {
    /// Build a projection plan from output expressions if every expression is an `InputRef`
    /// referencing either `0..outer_width` or `outer_width..(outer_width + inner_width)`.
    /// Returns `None` for non-trivial expressions or out-of-range references.
    pub(super) fn compile(exprs: &[BoundExpr], outer_width: usize, inner_width: usize) -> Option<Vec<Self>> {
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
    pub(super) fn project_match_into(plan: &[Self], outer: &[Datum], inner: &[Datum], out: &mut Row) {
        out.clear();
        out.reserve(plan.len());
        for &slot in plan {
            out.push(match slot {
                Self::FromOuter(i) => outer[i].clone(),
                Self::FromInner(i) => inner[i].clone(),
            });
        }
    }

    #[inline]
    pub(super) fn project_outer_padded_into(plan: &[Self], outer: &[Datum], out: &mut Row) {
        out.clear();
        out.reserve(plan.len());
        for &slot in plan {
            out.push(match slot {
                Self::FromOuter(i) => outer[i].clone(),
                Self::FromInner(_) => Datum::Null,
            });
        }
    }

    #[inline]
    pub(super) fn project_inner_padded_into(plan: &[Self], inner: &[Datum], out: &mut Row) {
        out.clear();
        out.reserve(plan.len());
        for &slot in plan {
            out.push(match slot {
                Self::FromOuter(_) => Datum::Null,
                Self::FromInner(i) => inner[i].clone(),
            });
        }
    }

    #[inline]
    pub(super) fn project_outer_only_into(plan: &[Self], outer: &[Datum], out: &mut Row) {
        out.clear();
        out.reserve(plan.len());
        for &slot in plan {
            out.push(match slot {
                Self::FromOuter(i) => outer[i].clone(),
                Self::FromInner(_) => Datum::Null,
            });
        }
    }

    #[inline]
    pub(super) fn project_inner_only_into(plan: &[Self], inner: &[Datum], out: &mut Row) {
        out.clear();
        out.reserve(plan.len());
        for &slot in plan {
            out.push(match slot {
                Self::FromInner(i) => inner[i].clone(),
                Self::FromOuter(_) => Datum::Null,
            });
        }
    }
}

impl RowSource for HashJoinOp {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if matches!(self.phase, Phase::Done) && self.pending.is_empty() {
            return Ok(None);
        }
        let cap = match self.join_type {
            JoinType::Semi | JoinType::Anti => self.outer_width,
            JoinType::RightSemi | JoinType::RightAnti => self.inner_width,
            _ => self.outer_width + self.inner_width,
        };
        let mut row = Vec::with_capacity(cap);
        if self.next_into(ex, &mut row)? {
            Ok(Some(row))
        } else {
            Ok(None)
        }
    }

    fn next_into(&mut self, ex: &mut Executor, out: &mut Row) -> Result<bool> {
        if !self.built && self.phase != Phase::Done && self.start(ex)? {
            self.phase = Phase::Done;
        }
        loop {
            if let Some(row) = self.pending.pop_front() {
                *out = row;
                return Ok(true);
            }
            match self.phase {
                Phase::Done => return Ok(false),
                Phase::InnerFirst => {
                    if self.tail_pos < self.data.len() {
                        let i = self.tail_pos;
                        self.tail_pos += 1;
                        let inner = self.data.row(i);
                        #[cfg(test)]
                        if let Some(plan) = &self.proj {
                            ProjSlot::project_inner_padded_into(plan, inner, out);
                            return Ok(true);
                        }
                        fill_padded_inner(out, self.outer_width, inner);
                        return Ok(true);
                    }
                    self.phase = Phase::Probe;
                    self.tail_pos = 0;
                    continue;
                }
                Phase::Tail => {
                    let limit = if self.tail_order.is_empty() { self.data.len() } else { self.tail_order.len() };
                    while self.tail_pos < limit {
                        let i = if self.tail_order.is_empty() { self.tail_pos } else { self.tail_order[self.tail_pos] };
                        self.tail_pos += 1;
                        if !self.data.is_matched(i) {
                            let inner = self.data.row(i);
                            if self.join_type == JoinType::RightAnti {
                                #[cfg(test)]
                                if let Some(plan) = &self.proj {
                                    ProjSlot::project_inner_only_into(plan, inner, out);
                                    return Ok(true);
                                }
                                out.clear();
                                out.extend(inner.iter().cloned());
                                return Ok(true);
                            }
                            #[cfg(test)]
                            if let Some(plan) = &self.proj {
                                ProjSlot::project_inner_padded_into(plan, inner, out);
                                return Ok(true);
                            }
                            fill_padded_inner(out, self.outer_width, inner);
                            return Ok(true);
                        }
                    }
                    if self.advance_batch(ex)? {
                        self.phase = Phase::Probe;
                        continue;
                    }
                    self.phase = Phase::Done;
                    return Ok(false);
                }
                Phase::Probe => {}
            }

            ex.tick(&mut self.ticks)?;
            let mut probe = match self.probe.take() {
                Some(p) => p,
                None => match self.next_outer_for_batch(ex)? {
                    Some((row, key, int_cand)) => Probe { row, key, next_cand: 0, int_cand, matched: false },
                    None => {
                        if self.need_tail && !self.data.is_empty() && !self.keyless_inner_first() {
                            let emit_tail = match &mut self.shared {
                                Some(handle) => {
                                    let winner = handle.table.finish_probe(ex)?;
                                    handle.probe_done = true;
                                    winner
                                }
                                None => true,
                            };
                            self.phase = if emit_tail { Phase::Tail } else { Phase::Done };
                        } else if self.advance_batch(ex)? {
                            self.phase = Phase::Probe;
                        } else {
                            self.phase = Phase::Done;
                        }
                        self.tail_pos = 0;
                        continue;
                    }
                },
            };

            // Examine the next candidate of this outer row's bucket (one per loop turn, so output
            // stays lazy and interrupts are polled between candidates). PG's `nodeHash.c` adds each
            // inner tuple at the head of its chain, so the newest inner row is the first candidate.
            // Keyless FULL JOIN stands in for PG's `Merge Full Join`: constant-false/null emits
            // inner rows first and skips probing; otherwise walk forward in scan order.
            let keyless_full = self.join_type == JoinType::Full && self.outer_keys.is_empty() && self.inner_keys.is_empty();
            let cand = if self.keyless_inner_first() {
                None
            } else if matches!(self.data, TableData::LocalInt { .. }) {
                if probe.int_cand == NO_NEXT {
                    None
                } else {
                    let idx = probe.int_cand;
                    probe.int_cand = self.data.int_next(idx);
                    Some(idx)
                }
            } else {
                probe
                    .key
                    .as_ref()
                    .and_then(|k| self.data.bucket(k))
                    .and_then(|bucket| {
                        let at = if keyless_full {
                            Some(probe.next_cand)
                        } else {
                            bucket.len().checked_sub(probe.next_cand + 1)
                        };
                        at.and_then(|i| bucket.get(i))
                    })
                    .copied()
            };
            match cand {
                Some(idx) => {
                    probe.next_cand += 1;
                    // PG `nodeHashjoin.c`: in a right-semijoin, skip inner rows already matched.
                    if self.join_type == JoinType::RightSemi && self.data.is_matched(idx) {
                        self.probe = Some(probe);
                        continue;
                    }
                    let (is_match, filled_concat) = match &self.qual {
                        None => (true, false),
                        Some(_) => {
                            fill_concat(out, &probe.row, self.data.row(idx));
                            (eval_opt_qual(ex, &self.qual, out)?, true)
                        }
                    };
                    let mut keep = true;
                    self.removed += u64::from(!is_match);
                    if is_match {
                        let first_match = if self.track_matched { self.data.mark_matched(idx) } else { false };
                        probe.matched = true;
                        match self.join_type {
                            JoinType::Semi => {
                                #[cfg(test)]
                                if let Some(plan) = &self.proj {
                                    ProjSlot::project_outer_only_into(plan, &probe.row, out);
                                    self.probe_buf = probe.row;
                                    return Ok(true);
                                }
                                std::mem::swap(out, &mut probe.row);
                                self.probe_buf = probe.row;
                                return Ok(true);
                            }
                            JoinType::Anti => {
                                // A match disqualifies the outer row: nothing is emitted for it.
                                keep = false;
                            }
                            JoinType::RightSemi => {
                                // Emit each matching inner row at most once, even across parallel workers.
                                if first_match {
                                    let inner = self.data.row(idx);
                                    #[cfg(test)]
                                    if let Some(plan) = &self.proj {
                                        ProjSlot::project_inner_only_into(plan, inner, out);
                                        self.probe = Some(probe);
                                        return Ok(true);
                                    }
                                    out.clear();
                                    out.extend(inner.iter().cloned());
                                    self.probe = Some(probe);
                                    return Ok(true);
                                }
                            }
                            JoinType::RightAnti => {
                                // Keep scanning the bucket so every matching inner row gets marked.
                            }
                            _ => {
                                let chain_done =
                                    probe.int_cand == NO_NEXT && matches!(self.data, TableData::LocalInt { .. });
                                #[cfg(test)]
                                if let Some(plan) = &self.proj {
                                    ProjSlot::project_match_into(plan, &probe.row, self.data.row(idx), out);
                                    if chain_done {
                                        self.probe_buf = probe.row;
                                    } else {
                                        self.probe = Some(probe);
                                    }
                                    return Ok(true);
                                }
                                if chain_done {
                                    if !filled_concat {
                                        std::mem::swap(out, &mut probe.row);
                                        out.extend(self.data.row(idx).iter().cloned());
                                    }
                                    self.probe_buf = probe.row;
                                    return Ok(true);
                                }
                                if !filled_concat {
                                    fill_concat(out, &probe.row, self.data.row(idx));
                                }
                                self.probe = Some(probe);
                                return Ok(true);
                            }
                        }
                    }
                    if keep {
                        self.probe = Some(probe);
                    } else {
                        self.probe_buf = probe.row;
                    }
                }
                None => {
                    // Bucket exhausted: this outer row is finished.
                    if !probe.matched {
                        match self.join_type {
                            JoinType::Left | JoinType::Full => {
                                #[cfg(test)]
                                if let Some(plan) = &self.proj {
                                    ProjSlot::project_outer_padded_into(plan, &probe.row, out);
                                    self.probe_buf = probe.row;
                                    return Ok(true);
                                }
                                std::mem::swap(out, &mut probe.row);
                                self.probe_buf = probe.row;
                                out.extend(std::iter::repeat_n(Datum::Null, self.inner_width));
                                return Ok(true);
                            }
                            JoinType::Anti => {
                                #[cfg(test)]
                                if let Some(plan) = &self.proj {
                                    ProjSlot::project_outer_only_into(plan, &probe.row, out);
                                    self.probe_buf = probe.row;
                                    return Ok(true);
                                }
                                std::mem::swap(out, &mut probe.row);
                                self.probe_buf = probe.row;
                                return Ok(true);
                            }
                            _ => {}
                        }
                    }
                    self.probe_buf = probe.row;
                }
            }
        }
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        if self.shared.is_some() {
            return Err(PgError::internal("cannot rescan a parallel shared hash join"));
        }
        // The epoch is read before the children are rescanned: their own frames must not count as
        // a change of the build side's inputs. Parameterized rescans always rebuild.
        // Spilled joins drop earlier batch files as they advance, so they always rebuild on rescan.
        let single_batch = self.spill.as_ref().is_none_or(|s| s.nbatch == 1);
        let reuse = self.built && single_batch && params.is_empty() && ex.epoch() == self.built_epoch;
        self.outer.rescan(ex, params)?;
        if reuse {
            self.data.reset_matched_local();
        } else {
            self.prior_report = self.report;
            self.built = false;
            self.data.clear_local();
            self.tail_order.clear();
            if let Some(sp) = self.spill.take() {
                let disk = sp.disk.clone();
                drop(sp);
                disk.flush_logs(ex.cx.se.services);
            }
            self.inner.rescan(ex, params)?;
        }
        self.phase = if self.keyless_inner_first() { Phase::InnerFirst } else { Phase::Probe };
        self.first_outer = None;
        self.probe = None;
        self.probe_buf.clear();
        self.pending.clear();
        self.tail_pos = 0;
        Ok(())
    }

    fn scan_counters(&self) -> ScanCounters {
        ScanCounters {
            hash_table: self.report,
            removed_by_join_filter: self.qual.as_ref().map(|_| self.removed),
            ..ScanCounters::default()
        }
    }
}

/// Fill `out` with `left ++ right`, reusing its allocation.
#[inline]
fn fill_concat(out: &mut Row, left: &[Datum], right: &[Datum]) {
    out.clear();
    out.reserve(left.len() + right.len());
    out.extend(left.iter().cloned());
    out.extend(right.iter().cloned());
}

/// Fill `out` with `outer_width` NULLs followed by `inner`, reusing its allocation.
#[inline]
fn fill_padded_inner(out: &mut Row, outer_width: usize, inner: &[Datum]) {
    out.clear();
    out.reserve(outer_width + inner.len());
    out.resize(outer_width, Datum::Null);
    out.extend(inner.iter().cloned());
}

/// `left ++ right` as a new row.
#[cfg(test)]
pub(super) fn concat(left: &[Datum], right: &[Datum]) -> Row {
    let mut row = Vec::with_capacity(left.len() + right.len());
    row.extend(left.iter().cloned());
    row.extend(right.iter().cloned());
    row
}
