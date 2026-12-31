//! Hash join batch advancement and outer-batch pulling helpers.
use std::collections::HashMap;

use pgarbor_common::Result;

use super::super::{
    batch_of, eval_key, extract_int_key, hash_int_key, increase_num_batches,
    increase_num_batches_int, FastIntBuildHasher, HashJoinOp, InnerEntry, OuterEntry,
    TableData, HASH_ENTRY_OVERHEAD, NO_NEXT,
};
use crate::runtime::Executor;
use crate::spill::{estimate_row_bytes, hash_bytes_u32};

impl HashJoinOp {
    /// Advance from `cur_batch` to the next batch with work to do (PG `ExecHashJoinNewBatch`).
    /// Returns `true` if a batch was loaded into `self.data` and `Phase::Probe` should resume.
    pub(super) fn advance_batch(&mut self, ex: &mut Executor) -> Result<bool> {
        let pads_outer = self.pads_outer();
        loop {
            let (next_batch, nbatch) = match &mut self.spill {
                Some(sp) => {
                    sp.outer_reader = None;
                    sp.disk.flush_logs(ex.cx.se.services);
                    let next = sp.cur_batch + 1;
                    if next >= sp.nbatch {
                        return Ok(false);
                    }
                    sp.cur_batch = next;
                    sp.batch_mem_used = 0;
                    sp.grow_enabled = true;
                    sp.entry_hashes.clear();
                    sp.entry_sizes.clear();
                    (next, sp.nbatch)
                }
                None => return Ok(false),
            };
            let _ = nbatch;

            self.data.clear_local();
            self.tail_order.clear();
            self.tail_pos = 0;

            let inner_reader = match &mut self.spill {
                Some(sp) => sp.inner_spills[next_batch].finish()?.map(|(r, _)| r),
                None => None,
            };

            let data = if let Some((_, inner_col)) = self.int_key {
                let mut table: HashMap<i64, usize, FastIntBuildHasher> = HashMap::with_hasher(FastIntBuildHasher);
                let mut next_link: Vec<usize> = Vec::new();
                let mut entries: Vec<InnerEntry> = Vec::new();
                let mut entry_keys: Vec<Option<i64>> = Vec::new();
                if let Some(mut reader) = inner_reader {
                    while let Some((hash, row)) = reader.next()? {
                        ex.tick(&mut self.ticks)?;
                        let Some(sp) = self.spill.as_mut() else { break };
                        let b = batch_of(hash, sp.nbuckets, sp.nbatch);
                        if b != next_batch {
                            sp.inner_spills[b].push(&sp.disk, sp.nbatch, hash, &row)?;
                            continue;
                        }
                        let key = extract_int_key(&row, inner_col)?;
                        if key.is_none() && !self.need_tail {
                            continue;
                        }
                        let entry_size = estimate_row_bytes(&row).saturating_add(HASH_ENTRY_OVERHEAD);
                        let idx = entries.len();
                        entries.push(InnerEntry { row, matched: false });
                        entry_keys.push(key);
                        if let Some(k) = key {
                            let prev = table.insert(k, idx).unwrap_or(NO_NEXT);
                            next_link.push(prev);
                        } else {
                            next_link.push(NO_NEXT);
                        }
                        sp.entry_hashes.push(hash);
                        sp.entry_sizes.push(entry_size);
                        sp.batch_mem_used = sp.batch_mem_used.saturating_add(entry_size);
                        sp.record_peak();
                        if sp.needs_split() {
                            increase_num_batches_int(sp, &mut table, &mut next_link, &mut entry_keys, &mut entries)?;
                        }
                    }
                }
                TableData::LocalInt { table, next_link, entries }
            } else {
                let mut table: HashMap<Vec<u8>, Vec<usize>> = HashMap::new();
                let mut entries: Vec<InnerEntry> = Vec::new();
                if let Some(mut reader) = inner_reader {
                    while let Some((hash, row)) = reader.next()? {
                        ex.tick(&mut self.ticks)?;
                        let Some(sp) = self.spill.as_mut() else { break };
                        let b = batch_of(hash, sp.nbuckets, sp.nbatch);
                        if b != next_batch {
                            sp.inner_spills[b].push(&sp.disk, sp.nbatch, hash, &row)?;
                            continue;
                        }
                        let encoded = eval_key(ex, &self.inner_keys, &self.key_cols, &row)?;
                        if encoded.is_none() && !self.need_tail {
                            continue;
                        }
                        let entry_size = estimate_row_bytes(&row)
                            .saturating_add(encoded.as_deref().map_or(0, <[u8]>::len))
                            .saturating_add(HASH_ENTRY_OVERHEAD);
                        let idx = entries.len();
                        entries.push(InnerEntry { row, matched: false });
                        if let Some(key) = encoded {
                            table.entry(key).or_default().push(idx);
                        }
                        sp.entry_hashes.push(hash);
                        sp.entry_sizes.push(entry_size);
                        sp.batch_mem_used = sp.batch_mem_used.saturating_add(entry_size);
                        sp.record_peak();
                        if sp.needs_split() {
                            increase_num_batches(sp, &mut table, &mut entries)?;
                        }
                    }
                }
                TableData::Local { table, entries }
            };

            let outer_finished = match &mut self.spill {
                Some(sp) => sp.outer_spills[next_batch].finish()?,
                None => None,
            };
            let current_nbatch = self.spill.as_ref().map_or(1, |s| s.nbatch);
            if data.is_empty() && !pads_outer {
                // Inner batch is empty and unmatched outer rows are not emitted.
                // Still forward any outer rows that belong to a higher batch if `nbatch` grew
                // after `outer_spills[next_batch]` was first written.
                if let Some((mut outer_reader, min_written)) = outer_finished
                    && min_written < current_nbatch {
                        while let Some((hash, row)) = outer_reader.next()? {
                            ex.tick(&mut self.ticks)?;
                            if let Some(sp) = self.spill.as_mut() {
                                let b = batch_of(hash, sp.nbuckets, sp.nbatch);
                                if b != next_batch {
                                    sp.outer_spills[b].push(&sp.disk, sp.nbatch, hash, &row)?;
                                }
                            }
                        }
                    }
                continue;
            }

            self.data = data;
            if let Some(sp) = &mut self.spill {
                sp.outer_reader = outer_finished.map(|(r, _)| r);
                if self.measured.is_none() {
                    let built = sp.report();
                    self.report = Some(self.prior_report.map_or(built, |before| before.and(built)));
                }
            }
            return Ok(true);
        }
    }

    /// Pull the next outer row destined for `cur_batch`, spilling rows for higher batches.
    #[inline]
    pub(super) fn next_outer_for_batch(&mut self, ex: &mut Executor) -> Result<Option<OuterEntry>> {
        loop {
            let cur_batch = self.spill.as_ref().map_or(0, |s| s.cur_batch);
            if cur_batch == 0 {
                let row = match self.first_outer.take() {
                    Some(row) => row,
                    None => {
                        let mut buf = std::mem::take(&mut self.probe_buf);
                        if !self.outer.next_into(ex, &mut buf)? {
                            self.probe_buf = buf;
                            return Ok(None);
                        }
                        buf
                    }
                };
                if let Some((outer_col, _)) = self.int_key {
                    let key = extract_int_key(&row, outer_col)?;
                    if let Some(sp) = self.spill.as_mut()
                        && sp.nbatch > 1 {
                            let hash = hash_int_key(key);
                            let b = batch_of(hash, sp.nbuckets, sp.nbatch);
                            if b != 0 {
                                sp.outer_spills[b].push(&sp.disk, sp.nbatch, hash, &row)?;
                                self.probe_buf = row;
                                continue;
                            }
                        }
                    let head = key.map_or(NO_NEXT, |k| self.data.int_head(k));
                    return Ok(Some((row, None, head)));
                }
                let key = eval_key(ex, &self.outer_keys, &self.key_cols, &row)?;
                if let Some(sp) = self.spill.as_mut()
                    && sp.nbatch > 1 {
                        let hash = key.as_deref().map_or(0, hash_bytes_u32);
                        let b = batch_of(hash, sp.nbuckets, sp.nbatch);
                        if b != 0 {
                            sp.outer_spills[b].push(&sp.disk, sp.nbatch, hash, &row)?;
                            self.probe_buf = row;
                            continue;
                        }
                    }
                return Ok(Some((row, key, NO_NEXT)));
            }
            let next_spilled = match &mut self.spill {
                Some(sp) => match &mut sp.outer_reader {
                    Some(reader) => reader.next()?,
                    None => None,
                },
                None => None,
            };
            let Some((hash, row)) = next_spilled else {
                return Ok(None);
            };
            ex.tick(&mut self.ticks)?;
            if let Some(sp) = self.spill.as_mut() {
                let b = batch_of(hash, sp.nbuckets, sp.nbatch);
                if b != cur_batch {
                    sp.outer_spills[b].push(&sp.disk, sp.nbatch, hash, &row)?;
                    continue;
                }
            }
            if let Some((outer_col, _)) = self.int_key {
                let key = extract_int_key(&row, outer_col)?;
                let head = key.map_or(NO_NEXT, |k| self.data.int_head(k));
                return Ok(Some((row, None, head)));
            }
            let key = eval_key(ex, &self.outer_keys, &self.key_cols, &row)?;
            return Ok(Some((row, key, NO_NEXT)));
        }
    }
}
