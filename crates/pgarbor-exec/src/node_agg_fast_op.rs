//! Fast-path `AggregateOp` execution for plain scalar and single-int-key hashed aggregates.

use super::*;

impl AggregateOp {
    /// Fast path for keyless scalar aggregates (`count(*)`, `count(col)`, `sum`/`avg`/`min`/`max`
    /// on `int4`/`int8`/`float8`).
    pub(super) fn consume_fast_plain(&mut self, ex: &mut Executor) -> Result<()> {
        let Some(specs) = self.fast_plain.as_deref() else { return Ok(()) };
        let mut accs: Vec<FastAgg> = specs.iter().copied().map(FastAggSpec::init).collect();
        let (mut consumed, mut finished) = (0u64, false);
        if let Ok(single_col) = FastAggSpec::single_col_of_specs(specs) {
            let folded = match (specs, accs.as_mut_slice()) {
                ([FastAggSpec::CountStar], [FastAgg::Count { n }]) => {
                    self.input.fold_plain_scalar(ex, None, &mut |_tag, _bits| {
                        *n += 1;
                        Ok(true)
                    })?
                }
                ([FastAggSpec::CountStar, FastAggSpec::SumInt4 { .. }], [FastAgg::Count { n }, FastAgg::SumInt4 { sum, has }]) => {
                    self.input.fold_plain_scalar(ex, single_col, &mut |tag, bits| {
                        match tag {
                            0x00 => {
                                *n += 1;
                                Ok(true)
                            }
                            0x04 => {
                                *n += 1;
                                *sum += i128::from(bits as u32 as i32);
                                *has = true;
                                Ok(true)
                            }
                            _ => Ok(false),
                        }
                    })?
                }
                _ => self.input.fold_plain_scalar(ex, single_col, &mut |tag, bits| {
                    // Validate every spec before mutating any accumulator on mismatch.
                    let all_ok = specs.iter().all(|s| matches!(
                        (*s, tag),
                        (FastAggSpec::CountStar | FastAggSpec::CountCol { .. }, _)
                            | (FastAggSpec::SumInt4 { .. } | FastAggSpec::AvgInt4 { .. } | FastAggSpec::MinInt4 { .. } | FastAggSpec::MaxInt4 { .. }, 0x00 | 0x04)
                            | (FastAggSpec::SumInt8 { .. } | FastAggSpec::AvgInt8 { .. } | FastAggSpec::MinInt8 { .. } | FastAggSpec::MaxInt8 { .. }, 0x00 | 0x05)
                            | (FastAggSpec::SumFloat8 { .. } | FastAggSpec::AvgFloat8 { .. } | FastAggSpec::MinFloat8 { .. } | FastAggSpec::MaxFloat8 { .. }, 0x00 | 0x07)
                    ));
                    if !all_ok {
                        return Ok(false);
                    }
                    for (spec, acc) in specs.iter().copied().zip(accs.iter_mut()) {
                        if !spec.step_scalar(acc, tag, bits)? {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                })?,
            };
            if let Some((n, done)) = folded {
                (consumed, finished) = (n, done);
            }
        }
        let out = if !finished && consumed == 0
            && let Some(row) = crate::batch::try_fast_scalar_agg(&mut *self.input, ex, self.calls.iter().map(|c| &c.call), &mut self.ticks)?
        { row } else {
            if !finished {
                let mut batch = crate::batch::RowBatch::new();
                while batch.fill(&mut *self.input, ex)? > 0 {
                    ex.check_interrupts()?;
                    for row in batch.as_slice() { for (spec, acc) in specs.iter().copied().zip(accs.iter_mut()) { spec.step(acc, row)?; } }
                }
            }
            accs.iter().map(FastAgg::finalize).collect::<Result<Vec<_>>>()?
        };
        if eval_opt_qual(ex, &self.having, &out)? {
            self.fast_out.push_back(out);
        } else {
            self.removed += 1;
        }
        Ok(())
    }

    /// Try the 128-row batched single-key `HashAgg` fast path (int4/int8/float8/text).
    pub(super) fn try_consume_fast_hash(&mut self, ex: &mut Executor) -> Result<bool> {
        if self.split != AggSplit::Simple || self.grouping || !self.rollups.is_empty()
            || self.sets.len() != 1 || self.sets[0].members != [0] || self.keys.len() != 1
            || self.memory.is_some() || self.having.is_some()
            || self.calls.iter().any(|c| c.catalog.is_some() || c.share_from.is_some() || !c.sort_keys.is_empty() || c.collation != 0)
        { return Ok(false); }
        self.spill_disk.configure_from_context(ex.cx);
        let allow_spill = cfg!(not(target_arch = "wasm32"));
        let hash_mem_limit = hash_mem(ex.cx).max(64 << 10);
        let init_parts = hash_choose_num_partitions(1000.0, DEFAULT_HASH_ENTRY_SIZE, 0, hash_mem_limit).0;
        let mem_limit = hash_agg_mem_limit(hash_mem_limit, init_parts);
        let mut spill: Option<HashAggSpill> = None;
        let (slot_order, set_def, disk) = (&mut self.tables[0].slot_order, &self.sets[0], &self.spill_disk);
        let has_order = slot_order.is_some();
        let mut on_group = |ex: &mut Executor, gi: usize, kd: &Datum| -> Result<()> {
            if slot_order.is_some() && let Some(procs) = set_def.hash_procs.as_deref() {
                match tuple_hash(ex, &set_def.key_cols, procs, std::slice::from_ref(kd)) {
                    Ok(h) => { if let Some(o) = slot_order.as_mut() { o.insert(h, gi); } }
                    Err(e) if e.sqlstate == pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED => *slot_order = None,
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        };
        let mut on_spill = |hash: u32, row: &Row, ngroups: usize, est_bytes: usize| -> Result<usize> {
            let mut next_lim = mem_limit;
            if spill.is_none() {
                let entry_size = (est_bytes as f64 / ngroups.max(1) as f64).max(DEFAULT_HASH_ENTRY_SIZE);
                let (s, lim) = HashAggSpill::init(0, ngroups.max(64) as f64, entry_size, hash_mem_limit);
                spill = Some(s);
                next_lim = lim;
            }
            if let Some(s) = spill.as_mut() { s.spill_tuple(disk, hash, row)?; }
            Ok(next_lim)
        };
        let mut hooks = crate::batch_hashagg::FastHashHooks {
            mem_limit,
            on_new_group: has_order.then_some(&mut on_group),
            on_spill: allow_spill.then_some(&mut on_spill),
        };
        let Some(out) = crate::batch_hashagg::try_fast_hash_agg(&mut *self.input, ex, &self.keys, self.calls.iter().map(|c| &c.call), &mut self.ticks, &mut hooks)? else {
            return Ok(false);
        };
        if out.spilled {
            self.spill_stats.spilled = true;
            if let Some(s) = spill { s.finish(0, &mut self.spill_batches, &mut self.spill_stats)?; }
        }
        self.spill_disk.flush_logs(ex.cx.se.services);
        self.spill_stats.peak_memory_bytes = self.spill_stats.peak_memory_bytes.max(out.peak_mem_bytes);
        self.spill_stats.disk_kilobytes = self.spill_stats.disk_kilobytes.max(self.spill_disk.peak_block_kilobytes());
        match self.tables[0].slot_order.as_ref().map(SimpleHashOrder::emit_order) {
            Some(order) => {
                let mut rows: Vec<Option<Row>> = out.rows.into_iter().map(Some).collect();
                for gi in order { if let Some(r) = rows[gi].take() { self.fast_out.push_back(r); } }
            }
            None => self.fast_out.extend(out.rows),
        }
        self.emit_set = self.sets.len();
        self.emit_idx = 0;
        Ok(true)
    }

    /// Fast path for single-integer-key `HashAgg` with unboxed scalar accumulators and zero
    /// per-row key/arg allocations.
    pub(super) fn consume_fast_int_hash(&mut self, ex: &mut Executor) -> Result<()> {
        self.spill_disk.configure_from_context(ex.cx);
        let Some(spec) = self.fast_int_hash.as_ref() else { return Ok(()) };
        let (key_col, key_ty_oid, naggs) = (spec.key_col, spec.key_ty_oid, spec.aggs.len());
        let allow_spill = cfg!(not(target_arch = "wasm32"));
        let hash_mem_limit = hash_mem(ex.cx).max(64 << 10);
        let init_parts = hash_choose_num_partitions(1000.0, DEFAULT_HASH_ENTRY_SIZE, 0, hash_mem_limit).0;
        let mut mem_limit = hash_agg_mem_limit(hash_mem_limit, init_parts);
        let (mut est_bytes, mut peak_mem, mut spill_mode) = (0usize, 0usize, false);
        let mut spill: Option<HashAggSpill> = None;
        self.fast_state.clear(); self.fast_state.active = true;
        let mut map = std::mem::take(&mut self.fast_state.map);
        let mut null_group = self.fast_state.null_group;
        let mut keys = std::mem::take(&mut self.fast_state.keys);
        let mut accs = std::mem::take(&mut self.fast_state.accs);
        let (aggs_spec, mut row) = (spec.aggs.clone(), Row::new());
        while self.input.next_into(ex, &mut row)? {
            ex.tick(&mut self.ticks)?;
            let key = extract_int_key_datum(&row, key_col)?;
            let found = match key { Some(k) => map.get(&k).copied(), None => null_group };
            if let Some(gi) = found {
                let base = gi * naggs;
                for i in 0..naggs { aggs_spec[i].step(&mut accs[base + i], &row)?; }
                continue;
            }
            if allow_spill && !spill_mode && !keys.is_empty() && est_bytes > mem_limit {
                spill_mode = true;
                let entry_size = (est_bytes as f64 / keys.len().max(1) as f64).max(DEFAULT_HASH_ENTRY_SIZE);
                let (s, lim) = HashAggSpill::init(0, keys.len().max(64) as f64, entry_size, hash_mem_limit);
                spill = Some(s); mem_limit = lim;
            }
            if spill_mode {
                if let Some(s) = spill.as_mut() {
                    let hash = match key { Some(k) => hash_bytes_u32(&k.to_le_bytes()), None => hash_bytes_u32(&[]) };
                    s.spill_tuple(&self.spill_disk, hash, &row)?;
                }
                continue;
            }
            let gi = keys.len(); keys.push(key);
            for spec in aggs_spec.iter().take(naggs) { let mut acc = spec.init(); spec.step(&mut acc, &row)?; accs.push(acc); }
            match key { Some(k) => { map.insert(k, gi); } None => { null_group = Some(gi); } }
            if self.tables[0].slot_order.is_some() && let Some(procs) = self.sets[0].hash_procs.as_deref() {
                let kd = int_key_to_datum(key_ty_oid, key);
                match tuple_hash(ex, &self.sets[0].key_cols, procs, std::slice::from_ref(&kd)) {
                    Ok(h) => { if let Some(order) = self.tables[0].slot_order.as_mut() { order.insert(h, gi); } }
                    Err(e) if e.sqlstate == pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED => { self.tables[0].slot_order = None; }
                    Err(e) => return Err(e),
                }
            }
            est_bytes = est_bytes.saturating_add(48 + naggs * 32); peak_mem = peak_mem.max(est_bytes);
        }
        if spill_mode { self.spill_stats.spilled = true; if let Some(s) = spill { s.finish(0, &mut self.spill_batches, &mut self.spill_stats)?; } }
        self.spill_disk.flush_logs(ex.cx.se.services);
        self.spill_stats.peak_memory_bytes = self.spill_stats.peak_memory_bytes.max(peak_mem);
        self.spill_stats.disk_kilobytes = self.spill_stats.disk_kilobytes.max(self.spill_disk.peak_block_kilobytes());
        self.fast_state.map = map; self.fast_state.null_group = null_group; self.fast_state.keys = keys; self.fast_state.accs = accs;
        Ok(())
    }
}
