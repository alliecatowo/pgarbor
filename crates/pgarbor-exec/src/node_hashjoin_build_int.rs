//! Single-integer-key hash join build fast path (`HashMap<i64, usize, FastIntBuildHasher>`).

use std::collections::HashMap;

use pgarbor_common::Result;
use pgarbor_types::join_key::widen_join_key;
use pgarbor_types::{oids, Datum, TypeId};

use super::build::HashJoinOp;
use super::{
    batch_of, extract_int_key, hash_int_key, increase_num_batches_int, FastIntBuildHasher,
    InnerEntry, TableData, HASH_ENTRY_OVERHEAD, NO_NEXT,
};
use crate::hash_join_space;
use crate::memory_model::raw_minimal_tuple;
use crate::runtime::Executor;
use crate::spill::estimate_row_bytes;

impl HashJoinOp {
    /// Single-integer-key build using `HashMap<i64, usize, FastIntBuildHasher>` + intrusive chain.
    pub(super) fn build_int(&mut self, ex: &mut Executor, inner_col: usize) -> Result<()> {
        let init_cap = self
            .measured
            .as_ref()
            .map_or(self.expected_inner_rows, |(_, s)| s.buckets().max(self.expected_inner_rows))
            .clamp(16, 1 << 20);
        let mut table: HashMap<i64, usize, FastIntBuildHasher> =
            HashMap::with_capacity_and_hasher(init_cap.min(1 << 20), FastIntBuildHasher);
        let mut next_link: Vec<usize> = Vec::with_capacity(init_cap.min(1 << 20));
        let mut entries: Vec<InnerEntry> = Vec::with_capacity(init_cap.min(1 << 20));
        let mut entry_keys: Vec<Option<i64>> = Vec::new();
        let tail_nbuckets = self.tail_nbuckets.filter(|_| !self.keyless_inner_first() && self.need_tail);
        let key_types: Vec<TypeId> = self.key_cols.iter().map(|k| k.ty).collect();
        let mut tail_buckets: Vec<(usize, usize)> = Vec::new();
        let mut measured_sizes: Option<Vec<usize>> = self.measured.as_ref().map(|_| Vec::new());
        let mut measured_hashes: Vec<u32> = Vec::new();
        let mut measure_ok = self.measured.is_some();

        let mut spill = self.init_spill(ex.cx);

        while let Some(row) = self.inner.next(ex)? {
            ex.tick(&mut self.ticks)?;
            let key = extract_int_key(&row, inner_col)?;
            if key.is_none() && !self.need_tail {
                continue;
            }
            if measure_ok
                && let (Some((types, _)), Some(sizes)) = (&self.measured, &mut measured_sizes) {
                    match raw_minimal_tuple(ex.cx, types, &row) {
                        Some(tuple) => {
                            sizes.push(tuple + hash_join_space::TUPLE_OVERHEAD);
                            let vd = match key {
                                Some(k) => widen_join_key(
                                    match key_types[0].oid {
                                        oids::INT2 => Datum::Int2(k as i16),
                                        oids::INT4 => Datum::Int4(k as i32),
                                        _ => Datum::Int8(k),
                                    },
                                    key_types[0],
                                ),
                                None => Datum::Null,
                            };
                            measured_hashes.push(hash_join_space::hash_keys(ex, &key_types, &[vd])?);
                        }
                        None => measure_ok = false,
                    }
                }
            let hash = hash_int_key(key);
            if let Some(sp) = spill.as_mut() {
                sp.total_inner_rows += 1;
                let b = batch_of(hash, sp.nbuckets, sp.nbatch);
                if b != 0 {
                    sp.inner_spills[b].push(&sp.disk, sp.nbatch, hash, &row)?;
                    continue;
                }
                let entry_size = estimate_row_bytes(&row).saturating_add(HASH_ENTRY_OVERHEAD);
                let idx = entries.len();
                entries.push(InnerEntry { row, matched: false });
                entry_keys.push(key);
                if let Some(k) = key {
                    let prev = table.insert(k, idx).unwrap_or(NO_NEXT);
                    next_link.push(prev);
                    if let Some(nbuckets) = tail_nbuckets
                        && sp.nbatch == 1 {
                            let vd = match key_types[0].oid {
                                oids::INT2 => Datum::Int2(k as i16),
                                oids::INT4 => Datum::Int4(k as i32),
                                _ => Datum::Int8(k),
                            };
                            let h = hash_join_space::hash_keys(ex, &key_types, &[vd])?;
                            tail_buckets.push(((h as usize) & (nbuckets - 1), idx));
                        }
                } else {
                    next_link.push(NO_NEXT);
                    if tail_nbuckets.is_some() && sp.nbatch == 1 {
                        tail_buckets.push((0, idx));
                    }
                }
                sp.entry_hashes.push(hash);
                sp.entry_sizes.push(entry_size);
                sp.batch_mem_used = sp.batch_mem_used.saturating_add(entry_size);
                sp.record_peak();
                if sp.needs_split() {
                    increase_num_batches_int(sp, &mut table, &mut next_link, &mut entry_keys, &mut entries)?;
                }
            } else {
                let idx = entries.len();
                entries.push(InnerEntry { row, matched: false });
                if let Some(k) = key {
                    let prev = table.insert(k, idx).unwrap_or(NO_NEXT);
                    next_link.push(prev);
                    if let Some(nbuckets) = tail_nbuckets {
                        let vd = match key_types[0].oid {
                            oids::INT2 => Datum::Int2(k as i16),
                            oids::INT4 => Datum::Int4(k as i32),
                            _ => Datum::Int8(k),
                        };
                        let h = hash_join_space::hash_keys(ex, &key_types, &[vd])?;
                        tail_buckets.push(((h as usize) & (nbuckets - 1), idx));
                    }
                } else {
                    next_link.push(NO_NEXT);
                    if tail_nbuckets.is_some() {
                        tail_buckets.push((0, idx));
                    }
                }
            }
        }
        let spilled = spill.as_ref().is_some_and(|s| s.nbatch > 1);
        self.tail_order = if !spilled && tail_nbuckets.is_some() {
            tail_buckets.sort_unstable_by_key(|&(bucket, idx)| (bucket, std::cmp::Reverse(idx)));
            tail_buckets.into_iter().map(|(_, idx)| idx).collect()
        } else {
            Vec::new()
        };
        self.built = true;
        self.built_epoch = ex.epoch();
        if let Some((_, size)) = &self.measured {
            if let Some(sizes) = measured_sizes.filter(|_| measure_ok) {
                let built = hash_join_space::report(*size, &sizes, || Ok(measured_hashes))?;
                self.report = Some(self.prior_report.map_or(built, |before| before.and(built)));
            } else {
                self.report = None;
            }
        } else if spilled
            && let Some(sp) = &spill {
                let built = sp.report();
                self.report = Some(self.prior_report.map_or(built, |before| before.and(built)));
            }
        self.spill = spill;
        self.data = TableData::LocalInt { table, next_link, entries };
        Ok(())
    }
}
