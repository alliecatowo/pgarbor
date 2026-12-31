//! Core `AggregateOp` combine, consume, spill-refill, and hashed/sorted emission methods.

use super::*;

impl AggregateOp {
    /// Hashed mode: consume the whole input into one hash table per grouping set.
    /// The final step: put together the states the participants ended up with.
    fn combine(&mut self, ex: &mut Executor) -> Result<()> {
        let parts = self.input.take_partial(ex)?.ok_or_else(|| PgError::internal("no partial aggregation below"))?;
        let mut groups: Vec<Group> = parts.into_iter().flat_map(|p| p.0).collect();
        groups.sort_by_key(|g| g.place);
        let (Some(set), Some(table)) = (self.sets.first(), self.tables.first_mut()) else { return Ok(()) };
        for group in groups {
            ex.tick(&mut self.ticks)?;
            let member_vals: Vec<Datum> = set.members.iter().map(|&k| group.keys[k].clone()).collect();
            let (found, bytes) = lookup_group(&ex.se().env, set, table, &member_vals)?;
            match found {
                None => {
                    let gi = table.groups.len();
                    match bytes {
                        Some(bytes) => {
                            table.index.insert(bytes, gi);
                        }
                        None => table.unkeyed.push(gi),
                    }
                    table.groups.push(group);
                }
                Some(at) => {
                    for ((c, into), from) in self.calls.iter().zip(&mut table.groups[at].insts).zip(group.insts) {
                        match (&mut into.state, &from.state) {
                            (GroupState::Builtin(a), GroupState::Builtin(b)) => {
                                let partial = b.partial().ok_or_else(|| PgError::internal("this aggregate state cannot be combined"))?;
                                with_collated_ctx(&*ex.cx, c.collation, &c.call.arg_types, c.call.result_type, |fc| a.combine(partial, fc))?;
                            }
                            (
                                GroupState::Catalog { value: dst, no_transition_value: dst_empty },
                                GroupState::Catalog { value: src, no_transition_value: src_empty },
                            ) => {
                                let catalog = c.catalog.as_ref().ok_or_else(|| PgError::internal("missing aggregate definition"))?;
                                let combine = catalog.combine_fn.as_ref().ok_or_else(|| PgError::internal("this aggregate state cannot be combined"))?;
                                if combine.strict {
                                    if src.is_null() {
                                        continue;
                                    }
                                    if *dst_empty {
                                        *dst = src.clone();
                                        *dst_empty = *src_empty;
                                        continue;
                                    }
                                    if dst.is_null() {
                                        continue;
                                    }
                                }
                                *dst = combine.call(ex, vec![dst.clone(), src.clone()], &catalog.combine_types, catalog.state_type, catalog.collation)?;
                                *dst_empty = false;
                            }
                            _ => return Err(PgError::internal("combining unlike aggregate states")),
                        }
                    }
                }
            }
        }
        if !self.merge.is_empty() {
            let keys: Vec<SortKeyRt> = self.merge.iter().map(|(_, k)| k.clone()).collect();
            let mut order: Vec<(Vec<Datum>, Group)> = std::mem::take(&mut table.groups)
                .into_iter()
                .map(|g| (self.merge.iter().map(|(at, _)| g.keys[*at].clone()).collect(), g))
                .collect();
            crate::sortutil::sort_pairs(ex, &keys, &mut order)?;
            table.groups = order.into_iter().map(|(_, g)| g).collect();
        }
        Ok(())
    }

    /// Summary of spilled hash aggregation batches and temporary disk usage.
    #[cfg(test)]
    pub(crate) fn spill_stats(&self) -> HashSpillStats {
        self.spill_stats
    }

    fn total_hashed_groups(&self) -> usize {
        self.sets
            .iter()
            .zip(&self.tables)
            .filter(|(s, _)| !s.members.is_empty())
            .map(|(_, t)| t.groups.len())
            .sum()
    }

    /// Track a newly created group in `self.memory` (when EXPLAIN ANALYZE stats are collected).
    fn track_new_group(&mut self, cx: &ExecContext, hashed_idx: usize, set_idx: usize, group_keys: &[Datum]) {
        if self.memory.is_some() {
            let members = &self.sets[set_idx].members;
            let types: Vec<TypeId> = members.iter().map(|m| self.key_types[*m].0).collect();
            let keys: Vec<Datum> = members.iter().map(|m| group_keys[*m].clone()).collect();
            let sized = self.memory.as_mut().and_then(|m| m.add_group(cx, hashed_idx, &types, &keys));
            if sized.is_none() {
                self.memory = None;
            }
        }
    }

    /// PG `agg_fill_hash_table`: consume the input into per-set hash tables, spilling new groups to
    /// partitioned temporary batch files when memory exceeds `hash_mem_limit`.
    pub(super) fn consume(&mut self, ex: &mut Executor) -> Result<()> {
        self.spill_disk.configure_from_context(ex.cx);
        if self.split == AggSplit::Final {
            self.combine(ex)?;
        }
        let allow_spill = self.split == AggSplit::Simple
            && cfg!(not(target_arch = "wasm32"))
            && self.sets.iter().all(|s| !has_record_key(&ex.se().env, &s.key_cols));
        let hash_mem_limit = hash_mem(ex.cx).max(64 << 10);
        let init_parts = hash_choose_num_partitions(1000.0, DEFAULT_HASH_ENTRY_SIZE, 0, hash_mem_limit).0;
        let mut mem_limit = hash_agg_mem_limit(hash_mem_limit, init_parts);
        let mut est_bytes: usize = 0;
        let mut peak_mem: usize = 0;
        let mut spill_mode = false;
        let mut spills: Vec<Option<HashAggSpill>> = std::iter::repeat_with(|| None).take(self.sets.len()).collect();

        loop {
            let next = if self.split == AggSplit::Final { None } else { self.input.next(ex)? };
            let Some(row) = next else { break };
            ex.tick(&mut self.ticks)?;
            let kv = eval_exprs(ex, &self.keys, &row)?;
            let mut hashed = 0;
            for si in 0..self.sets.len() {
                if self.sets[si].members.is_empty() {
                    let gi = find_or_create(ex, &self.calls, &self.sets[si], &mut self.tables[si], &kv, &row)?;
                    feed_row(ex, &self.calls, &mut self.tables[si].groups[gi].insts, &row, None)?;
                    continue;
                }
                let member_vals: Vec<Datum> = self.sets[si].members.iter().map(|&k| kv[k].clone()).collect();
                let (found, key_bytes) = lookup_group(&ex.se().env, &self.sets[si], &self.tables[si], &member_vals)?;
                if let Some(gi) = found {
                    let memory = self.memory.as_mut().map(|m| (m, hashed, gi));
                    feed_row(ex, &self.calls, &mut self.tables[si].groups[gi].insts, &row, memory)?;
                    hashed += 1;
                    continue;
                }
                // PG `hash_agg_check_limits` + `hash_agg_enter_spill_mode`: only spill once at least
                // one group resides in memory so every pass is guaranteed to make progress.
                if allow_spill && !spill_mode && self.total_hashed_groups() > 0 && est_bytes > mem_limit {
                    spill_mode = true;
                    let mut new_limit = mem_limit;
                    for ((set, table), spill_slot) in self.sets.iter().zip(&self.tables).zip(&mut spills) {
                        if !set.members.is_empty() {
                            let est_groups = (table.groups.len().max(64)) as f64;
                            let entry_size = if table.groups.is_empty() {
                                DEFAULT_HASH_ENTRY_SIZE
                            } else {
                                (est_bytes as f64 / self.total_hashed_groups().max(1) as f64).max(DEFAULT_HASH_ENTRY_SIZE)
                            };
                            let (spill, lim) = HashAggSpill::init(0, est_groups, entry_size, hash_mem_limit);
                            *spill_slot = Some(spill);
                            new_limit = lim;
                        }
                    }
                    mem_limit = new_limit;
                }
                if spill_mode {
                    if let (Some(spill), Some(bytes)) = (spills[si].as_mut(), key_bytes.as_deref()) {
                        let hash = hash_bytes_u32(bytes);
                        spill.spill_tuple(&self.spill_disk, hash, &row)?;
                    }
                    hashed += 1;
                    continue;
                }
                // Insert new group in memory.
                let mut keys = vec![Datum::Null; kv.len()];
                for &k in &self.sets[si].members {
                    keys[k] = kv[k].clone();
                }
                let insts = new_instances(ex, &self.calls, &row)?;
                let place = self.place.as_ref().map_or(0, |p| p.load(std::sync::atomic::Ordering::Relaxed));
                let gi = self.tables[si].groups.len();
                self.tables[si].groups.push(Group { place, keys, insts });
                match key_bytes {
                    Some(bytes) => {
                        self.tables[si].index.insert(bytes, gi);
                        if self.tables[si].slot_order.is_some()
                            && let Some(procs) = self.sets[si].hash_procs.as_deref()
                        {
                            match tuple_hash(ex, &self.sets[si].key_cols, procs, &member_vals) {
                                Ok(h) => {
                                    if let Some(order) = self.tables[si].slot_order.as_mut() {
                                        order.insert(h, gi);
                                    }
                                }
                                Err(e) if e.sqlstate == pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED => {
                                    self.tables[si].slot_order = None;
                                }
                                Err(e) => return Err(e),
                            }
                        }
                    }
                    None => self.tables[si].unkeyed.push(gi),
                }
                est_bytes = est_bytes.saturating_add(estimate_group_bytes(&member_vals, self.calls.len()));
                peak_mem = peak_mem.max(est_bytes);
                let group_keys = self.tables[si].groups[gi].keys.clone();
                self.track_new_group(ex.cx, hashed, si, &group_keys);
                let memory = self.memory.as_mut().map(|m| (m, hashed, gi));
                feed_row(ex, &self.calls, &mut self.tables[si].groups[gi].insts, &row, memory)?;
                hashed += 1;
            }
        }
        // PG `hashagg_finish_initial_spills`.
        if spill_mode {
            self.spill_stats.spilled = true;
            for (si, spill) in spills.into_iter().enumerate() {
                if let Some(s) = spill {
                    s.finish(si, &mut self.spill_batches, &mut self.spill_stats)?;
                }
            }
        }
        self.spill_disk.flush_logs(ex.cx.se.services);
        self.spill_stats.peak_memory_bytes = self.spill_stats.peak_memory_bytes.max(peak_mem);
        self.spill_stats.disk_kilobytes = self.spill_stats.disk_kilobytes.max(self.spill_disk.peak_block_kilobytes());
        // An empty grouping set always yields its one group, even for empty input.
        let nulls = vec![Datum::Null; self.keys.len()];
        let empty: Row = Vec::new();
        for si in 0..self.sets.len() {
            if self.sets[si].members.is_empty() && self.tables[si].groups.is_empty() {
                find_or_create(ex, &self.calls, &self.sets[si], &mut self.tables[si], &nulls, &empty)?;
            }
        }
        Ok(())
    }

    /// PG `agg_refill_hash_table`: pop the next spilled batch and refill its hash table,
    /// recursively spilling to finer hash-bit partitions if it still exceeds `hash_mem_limit`.
    fn refill_hash_table(&mut self, ex: &mut Executor) -> Result<bool> {
        let Some(mut batch) = self.spill_batches.pop() else {
            return Ok(false);
        };
        for table in &mut self.tables {
            table.index.clear();
            table.unkeyed.clear();
            table.groups.clear();
            if let Some(order) = table.slot_order.as_mut() {
                order.clear();
            }
            table.emit_order = None;
        }
        if let Some(m) = self.memory.as_mut() {
            m.clear();
        }
        let hash_mem_limit = hash_mem(ex.cx).max(64 << 10);
        let init_parts = hash_choose_num_partitions(1000.0, DEFAULT_HASH_ENTRY_SIZE, batch.used_bits, hash_mem_limit).0;
        let mut mem_limit = hash_agg_mem_limit(hash_mem_limit, init_parts);
        let mut est_bytes: usize = 0;
        let mut peak_mem: usize = 0;
        let mut spill_mode = false;
        let mut child_spill: Option<HashAggSpill> = None;
        let can_split = batch.used_bits < 32;
        let si = batch.setno;
        let hashed_idx = self.sets[..si].iter().filter(|s| !s.members.is_empty()).count();

        while let Some((hash, row)) = batch.reader.next()? {
            ex.tick(&mut self.ticks)?;
            let kv = eval_exprs(ex, &self.keys, &row)?;
            let member_vals: Vec<Datum> = self.sets[si].members.iter().map(|&k| kv[k].clone()).collect();
            let (found, key_bytes) = lookup_group(&ex.se().env, &self.sets[si], &self.tables[si], &member_vals)?;
            if let Some(gi) = found {
                let memory = self.memory.as_mut().map(|m| (m, hashed_idx, gi));
                feed_row(ex, &self.calls, &mut self.tables[si].groups[gi].insts, &row, memory)?;
                continue;
            }
            if !spill_mode && can_split && !self.tables[si].groups.is_empty() && est_bytes > mem_limit {
                spill_mode = true;
                let entry_size = (est_bytes as f64 / self.tables[si].groups.len().max(1) as f64).max(DEFAULT_HASH_ENTRY_SIZE);
                let (s, new_limit) = HashAggSpill::init(
                    batch.used_bits,
                    self.tables[si].groups.len() as f64,
                    entry_size,
                    hash_mem_limit,
                );
                child_spill = Some(s);
                mem_limit = new_limit;
            }
            if spill_mode {
                if let Some(s) = child_spill.as_mut() {
                    s.spill_tuple(&self.spill_disk, hash, &row)?;
                }
                continue;
            }
            let mut keys = vec![Datum::Null; kv.len()];
            for &k in &self.sets[si].members {
                keys[k] = kv[k].clone();
            }
            let insts = new_instances(ex, &self.calls, &row)?;
            let gi = self.tables[si].groups.len();
            self.tables[si].groups.push(Group { place: 0, keys, insts });
            match key_bytes {
                Some(bytes) => {
                    self.tables[si].index.insert(bytes, gi);
                    if self.tables[si].slot_order.is_some()
                        && let Some(procs) = self.sets[si].hash_procs.as_deref()
                    {
                        match tuple_hash(ex, &self.sets[si].key_cols, procs, &member_vals) {
                            Ok(h) => {
                                if let Some(order) = self.tables[si].slot_order.as_mut() {
                                    order.insert(h, gi);
                                }
                            }
                            Err(e) if e.sqlstate == pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED => {
                                self.tables[si].slot_order = None;
                            }
                            Err(e) => return Err(e),
                        }
                    }
                }
                None => self.tables[si].unkeyed.push(gi),
            }
            est_bytes = est_bytes.saturating_add(estimate_group_bytes(&member_vals, self.calls.len()));
            peak_mem = peak_mem.max(est_bytes);
            let group_keys = self.tables[si].groups[gi].keys.clone();
            self.track_new_group(ex.cx, hashed_idx, si, &group_keys);
            let memory = self.memory.as_mut().map(|m| (m, hashed_idx, gi));
            feed_row(ex, &self.calls, &mut self.tables[si].groups[gi].insts, &row, memory)?;
        }
        // Explicitly drop the finished batch reader to reclaim its temp file before processing children.
        drop(batch.reader);
        if let Some(s) = child_spill {
            s.finish(si, &mut self.spill_batches, &mut self.spill_stats)?;
        }
        self.spill_stats.peak_memory_bytes = self.spill_stats.peak_memory_bytes.max(peak_mem);
        self.spill_stats.disk_kilobytes = self.spill_stats.disk_kilobytes.max(self.spill_disk.peak_block_kilobytes());
        self.emit_set = si;
        self.emit_idx = 0;
        Ok(true)
    }

    /// Hashed mode (PG `agg_retrieve_hash_table`): emit in-memory groups, then refill from spilled batches.
    pub(super) fn next_hashed(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if !self.consumed {
            if self.fast_plain.is_some() { self.consume_fast_plain(ex)?; self.consumed = true; return Ok(self.fast_out.pop_front()); }
            else if self.try_consume_fast_hash(ex)? { self.consumed = true; }
            else if self.fast_int_hash.is_some() { self.consume_fast_int_hash(ex)?; self.consumed = true; }
            else { self.consume(ex)?; self.consumed = true; }
        }
        if let Some(row) = self.fast_out.pop_front() {
            return Ok(Some(row));
        }
        if self.fast_plain.is_some() {
            return Ok(None);
        }
        if self.fast_state.active {
            let Some(spec) = self.fast_int_hash.as_ref() else {
                self.fast_state.active = false;
                return Ok(None);
            };
            let naggs = spec.aggs.len();
            let key_ty_oid = spec.key_ty_oid;
            if self.emit_idx == 0 && self.tables[0].emit_order.is_none() {
                self.tables[0].emit_order = self.tables[0].slot_order.as_ref().map(SimpleHashOrder::emit_order);
            }
            loop {
                let pos = self.emit_idx;
                let gi = match &self.tables[0].emit_order {
                    Some(order) => match order.get(pos) {
                        Some(&g) => g,
                        None => break,
                    },
                    None => {
                        if pos >= self.fast_state.keys.len() {
                            break;
                        }
                        pos
                    }
                };
                self.emit_idx += 1;
                let mut out = Vec::with_capacity(1 + naggs);
                out.push(int_key_to_datum(key_ty_oid, self.fast_state.keys[gi]));
                let base = gi * naggs;
                for i in 0..naggs {
                    out.push(self.fast_state.accs[base + i].finalize()?);
                }
                if eval_opt_qual(ex, &self.having, &out)? {
                    return Ok(Some(out));
                }
                self.removed += 1;
            }
            self.fast_state.clear();
            self.emit_set = self.sets.len();
            self.emit_idx = 0;
        }
        loop {
            while self.emit_set < self.sets.len() {
                let si = self.emit_set;
                if self.emit_idx == 0 && self.tables[si].emit_order.is_none() {
                    self.tables[si].emit_order = self.tables[si].slot_order.as_ref().map(SimpleHashOrder::emit_order);
                }
                let pos = self.emit_idx;
                let gi = match &self.tables[si].emit_order {
                    Some(order) => match order.get(pos) {
                        Some(&g) => g,
                        None => {
                            self.emit_set += 1;
                            self.emit_idx = 0;
                            continue;
                        }
                    },
                    None => {
                        if pos >= self.tables[si].groups.len() {
                            self.emit_set += 1;
                            self.emit_idx = 0;
                            continue;
                        }
                        pos
                    }
                };
                self.emit_idx += 1;
                let group = &mut self.tables[si].groups[gi];
                if let Some(out) = emit_group(ex, &self.calls, &self.sets[si], self.grouping, group, &self.having)? {
                    return Ok(Some(out));
                }
                self.removed += 1;
            }
            if !self.refill_hash_table(ex)? {
                return Ok(None);
            }
        }
    }

    /// Streaming mode (`Sorted` input): a group ends when the next row's keys differ.
    pub(super) fn next_sorted(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        loop {
            if self.input_done {
                // The last group is the only one still open: its result (or the end) is the answer.
                let Some(mut group) = self.cur.take() else {
                    return Ok(None);
                };
                let out = emit_group(ex, &self.calls, &self.sets[0], false, &mut group, &self.having)?;
                self.removed += u64::from(out.is_none());
                return Ok(out);
            }
            let row = match self.input.next(ex)? {
                Some(r) => r,
                None => {
                    self.input_done = true;
                    continue;
                }
            };
            ex.tick(&mut self.ticks)?;
            let kv = eval_exprs(ex, &self.keys, &row)?;
            let same = match &self.cur {
                Some(g) => keys_match(ex, &self.key_types, &g.keys, &kv)?,
                None => false,
            };
            if same {
                if let Some(g) = self.cur.as_mut() {
                    feed_row(ex, &self.calls, &mut g.insts, &row, None)?;
                }
                continue;
            }
            let mut fresh = Group { place: 0, keys: kv, insts: new_instances(ex, &self.calls, &row)? };
            feed_row(ex, &self.calls, &mut fresh.insts, &row, None)?;
            if let Some(mut finished) = self.cur.replace(fresh) {
                if let Some(out) = emit_group(ex, &self.calls, &self.sets[0], false, &mut finished, &self.having)? {
                    return Ok(Some(out));
                }
                self.removed += 1;
            }
        }
    }
}
