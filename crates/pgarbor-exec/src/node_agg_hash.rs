//! Hash table ordering (`simplehash.h`), tuple hashing, and hash-agg spill helpers for [`super`].

use super::*;

/// Conservative default hash entry size estimate when no measured average exists yet.
pub(crate) const DEFAULT_HASH_ENTRY_SIZE: f64 = 64.0;

// PG 18.7 `src/include/lib/simplehash.h` constants for `TupleHashTable` ordering.
const SH_FILLFACTOR: f64 = 0.9;
const SH_GROW_MAX_DIB: u32 = 25;
const SH_GROW_MAX_MOVE: u32 = 150;
const SH_GROW_MIN_FILLFACTOR: f64 = 0.1;

/// PG 18.7 `murmurhash32` (`src/include/common/hashfn.h`).
pub(crate) fn murmurhash32(mut h: u32) -> u32 {
    h ^= h >> 16;
    h = h.wrapping_mul(0x85eb_ca6b);
    h ^= h >> 13;
    h = h.wrapping_mul(0xc2b2_ae35);
    h ^= h >> 16;
    h
}

/// PG 18.7 `hash_choose_num_buckets` (`src/backend/executor/nodeAgg.c:2058`).
pub(crate) fn hash_choose_num_buckets(hashentrysize: f64, ngroups: f64, memory: usize) -> usize {
    let max_nbuckets = ((memory as f64 / hashentrysize) as usize) >> 1;
    let want = (ngroups.max(1.0) as usize).min(max_nbuckets);
    want.max(1)
}

#[derive(Clone, Copy)]
pub(super) struct SimpleHashSlot {
    hash: u32,
    group: usize,
}

/// Mirrors PG 18.7 `simplehash.h` slot placement and backward iteration order so `HashAggregate`
/// outputs groups in the exact order PG 18.7 `ScanTupleHashTable` produces.
pub(crate) struct SimpleHashOrder {
    initial_buckets: usize,
    pub(super) slots: Vec<Option<SimpleHashSlot>>,
    pub(super) members: usize,
    grow_threshold: usize,
}

impl SimpleHashOrder {
    pub(crate) fn new(nbuckets: usize) -> Self {
        let initial_buckets = nbuckets.max(1);
        let size = ((initial_buckets as f64 / SH_FILLFACTOR) as usize).max(2).next_power_of_two();
        let grow_threshold = (size as f64 * SH_FILLFACTOR) as usize;
        Self { initial_buckets, slots: vec![None; size], members: 0, grow_threshold }
    }

    pub(crate) fn clear(&mut self) {
        let size = ((self.initial_buckets as f64 / SH_FILLFACTOR) as usize).max(2).next_power_of_two();
        self.slots.clear();
        self.slots.resize(size, None);
        self.members = 0;
        self.grow_threshold = (size as f64 * SH_FILLFACTOR) as usize;
    }

    pub(crate) fn insert(&mut self, hash: u32, group: usize) {
        loop {
            if self.members >= self.grow_threshold {
                let next = self.slots.len().saturating_mul(2);
                self.grow(next);
            }
            let size = self.slots.len();
            let mask = size - 1;
            let mut curelem = (hash as usize) & mask;
            let mut insertdist: u32 = 0;
            let mut restart = false;

            loop {
                let Some(existing) = self.slots[curelem] else {
                    self.slots[curelem] = Some(SimpleHashSlot { hash, group });
                    self.members += 1;
                    return;
                };
                let curdist = (curelem.wrapping_sub((existing.hash as usize) & mask) & mask) as u32;
                if insertdist > curdist {
                    let mut emptyelem = curelem;
                    let mut emptydist: u32 = 0;
                    loop {
                        emptyelem = (emptyelem + 1) & mask;
                        if self.slots[emptyelem].is_none() {
                            break;
                        }
                        emptydist = emptydist.saturating_add(1);
                        if emptydist > SH_GROW_MAX_MOVE
                            && (self.members as f64 / size as f64) >= SH_GROW_MIN_FILLFACTOR
                        {
                            self.grow_threshold = 0;
                            restart = true;
                            break;
                        }
                    }
                    if restart {
                        break;
                    }
                    let mut moveelem = emptyelem;
                    while moveelem != curelem {
                        let prevelem = moveelem.wrapping_sub(1) & mask;
                        self.slots[moveelem] = self.slots[prevelem];
                        moveelem = prevelem;
                    }
                    self.slots[curelem] = Some(SimpleHashSlot { hash, group });
                    self.members += 1;
                    return;
                }
                curelem = (curelem + 1) & mask;
                insertdist = insertdist.saturating_add(1);
                if insertdist > SH_GROW_MAX_DIB
                    && (self.members as f64 / size as f64) >= SH_GROW_MIN_FILLFACTOR
                {
                    self.grow_threshold = 0;
                    restart = true;
                    break;
                }
            }
            if !restart {
                return;
            }
        }
    }

    fn grow(&mut self, new_size: usize) {
        let old = std::mem::replace(&mut self.slots, vec![None; new_size]);
        let old_size = old.len();
        let start = old.iter().position(Option::is_none).unwrap_or(0);
        let mask = new_size - 1;
        for step in 1..=old_size {
            let idx = (start + step) & (old_size - 1);
            let Some(slot) = old[idx] else { continue };
            let mut curelem = (slot.hash as usize) & mask;
            let mut insertdist: u32 = 0;
            let mut pending = slot;
            loop {
                let Some(existing) = self.slots[curelem] else {
                    self.slots[curelem] = Some(pending);
                    break;
                };
                let curdist = (curelem.wrapping_sub((existing.hash as usize) & mask) & mask) as u32;
                if insertdist > curdist {
                    self.slots[curelem] = Some(pending);
                    pending = existing;
                    insertdist = curdist;
                }
                curelem = (curelem + 1) & mask;
                insertdist = insertdist.saturating_add(1);
            }
        }
        self.grow_threshold = (new_size as f64 * SH_FILLFACTOR) as usize;
    }

    /// PG `SH_START_ITERATE` + `SH_ITERATE`: start at the first empty bucket and walk backwards.
    pub(crate) fn emit_order(&self) -> Vec<usize> {
        let size = self.slots.len();
        let mask = size - 1;
        let Some(start) = self.slots.iter().position(Option::is_none) else {
            return self.slots.iter().filter_map(|s| s.map(|e| e.group)).collect();
        };
        let mut out = Vec::with_capacity(self.members);
        let mut cur = start.wrapping_sub(1) & mask;
        while cur != start {
            if let Some(slot) = self.slots[cur] {
                out.push(slot.group);
            }
            cur = cur.wrapping_sub(1) & mask;
        }
        out
    }
}

/// Resolve the PG hash opclass support proc (`HASHSTANDARD_PROC = 1`) for every key column of a set.
pub(crate) fn resolve_set_hash_procs(env: &pgarbor_catalog::CatalogEnv, key_cols: &[KeyColumn]) -> Option<Vec<Oid>> {
    use pgarbor_catalog::index_am::{support_proc, type_opclass};
    use pgarbor_catalog::model::IndexMethod;
    if key_cols.is_empty() || has_record_key(env, key_cols) {
        return None;
    }
    key_cols
        .iter()
        .map(|col| {
            let base_oid = pgarbor_types::registry::base_type(env, col.ty.oid);
            let opclass = type_opclass(env, base_oid, IndexMethod::Hash.am_oid())?;
            support_proc(env, opclass, 1)
        })
        .collect()
}

/// PG 18.7 `ExecBuildHash32FromAttrs` + `TupleHashTableHash_internal`.
pub(crate) fn tuple_hash(ex: &mut Executor, key_cols: &[KeyColumn], hash_procs: &[Oid], vals: &[Datum]) -> Result<u32> {
    let mut acc: u32 = 0;
    for (i, ((col, &proc), val)) in key_cols.iter().zip(hash_procs).zip(vals).enumerate() {
        if i > 0 {
            acc = acc.rotate_left(1);
        }
        if !val.is_null() {
            let base_oid = pgarbor_types::registry::base_type(&ex.se().env, col.ty.oid);
            let base_ty = if base_oid == col.ty.oid { col.ty } else { TypeId::of(base_oid) };
            let res = call_support_proc(ex, proc, std::slice::from_ref(val), &[base_ty], TypeId::INT4, col.collation)?;
            let h = match res {
                Datum::Int4(v) => v as u32,
                _ => return Err(PgError::internal("hash support function did not return integer")),
            };
            acc = if i == 0 { h } else { acc ^ h };
        }
    }
    Ok(murmurhash32(acc))
}

/// One active spilled partition set for a grouping set (PG `HashAggSpill`).
pub(super) struct HashAggSpill {
    partitions: Vec<Option<SpillBatchWriter>>,
    counts: Vec<u64>,
    shift: u32,
    mask: u32,
    used_bits: u32,
}

impl HashAggSpill {
    /// PG `hashagg_spill_init`: allocate partition slots and bit mask for the next hash slice.
    pub(super) fn init(used_bits: u32, input_groups: f64, hash_entry_size: f64, hash_mem_limit: usize) -> (Self, usize) {
        let (npartitions, partition_bits) =
            hash_choose_num_partitions(input_groups, hash_entry_size, used_bits, hash_mem_limit);
        let next_used = used_bits.saturating_add(partition_bits);
        let shift = 32u32.saturating_sub(next_used);
        let mask = if shift < 32 {
            ((npartitions as u32).wrapping_sub(1)) << shift
        } else {
            0
        };
        let mem_limit = hash_agg_mem_limit(hash_mem_limit, npartitions);
        let spill = Self {
            partitions: std::iter::repeat_with(|| None).take(npartitions).collect(),
            counts: vec![0; npartitions],
            shift,
            mask,
            used_bits: next_used,
        };
        (spill, mem_limit)
    }

    /// PG `hashagg_spill_tuple`: write `row` and `hash` to the partition selected by `hash`.
    pub(super) fn spill_tuple(&mut self, disk: &SpillDiskUsage, hash: u32, row: &[Datum]) -> Result<()> {
        let partition = if self.shift < 32 {
            ((hash & self.mask) >> self.shift) as usize
        } else {
            0
        };
        if self.partitions[partition].is_none() {
            self.partitions[partition] = Some(SpillBatchWriter::create(disk.clone())?);
        }
        let writer = self.partitions[partition].as_mut().ok_or_else(|| PgError::internal("missing spill partition writer"))?;
        writer.push(hash, row)?;
        self.counts[partition] += 1;
        Ok(())
    }

    /// PG `hashagg_spill_finish`: convert non-empty partitions into `SpillBatch` work items.
    pub(super) fn finish(self, setno: usize, batches: &mut Vec<SpillBatch>, stats: &mut HashSpillStats) -> Result<()> {
        for (i, writer) in self.partitions.into_iter().enumerate() {
            if let Some(w) = writer
                && self.counts[i] > 0 {
                    let reader = w.finish()?;
                    batches.push(SpillBatch { setno, used_bits: self.used_bits, reader });
                    stats.batches += 1;
                }
        }
        Ok(())
    }
}

/// One queued batch of spilled tuples to refill into the hash table (PG `HashAggBatch`).
pub(super) struct SpillBatch {
    pub(super) setno: usize,
    pub(super) used_bits: u32,
    pub(super) reader: SpillBatchReader,
}
