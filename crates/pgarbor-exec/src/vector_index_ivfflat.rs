//! Persistent KV-backed IVFFlat clustering, build, maintenance, and probe search.

use std::collections::{BTreeMap, HashMap};
use std::ops::Bound;

use pgarbor_catalog::index_am::VectorMetric;
use pgarbor_common::kv::prefix_upper_bound;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::contrib::vector::Sparsevec;

use super::codec::{
    centroid_key, elem_distance, elem_from_query_f32, list_entry_key, list_prefix,
    mask_trailing_bits, meta_key, metric_to_u8, next_rand_u64, rand_unit_f64, rev_key, Elem,
};
use super::meta::IvfflatMeta;
use super::{
    kv_scan_vec, Executor, IterativeScan, VectorIndexInfo, DEFAULT_IVFFLAT_PROBES, MAX_LLOYD_ITERS,
    MAX_SCAN_TUPLES,
};

// ---------------------------------------------------------------------------------------------
// IVFFlat algorithm
// ---------------------------------------------------------------------------------------------

pub(super) fn load_ivfflat_meta(ex: &mut Executor, idx_oid: Oid) -> Result<Option<IvfflatMeta>> {
    match ex.txn().get(&meta_key(idx_oid))? {
        Some(bytes) => Ok(Some(IvfflatMeta::decode(&bytes)?)),
        None => Ok(None),
    }
}

pub(super) fn nearest_centroid(metric: VectorMetric, centroids: &[Elem], elem: &Elem) -> Result<u32> {
    let mut best_id = 0u32;
    let mut best_dist = f64::INFINITY;
    for (i, c) in centroids.iter().enumerate() {
        let d = elem_distance(metric, elem, c);
        if d < best_dist {
            best_dist = d;
            best_id = u32::try_from(i).map_err(|_| {
                PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "IVFFlat centroid index exceeds u32 limit")
            })?;
        }
    }
    Ok(best_id)
}

pub(super) fn load_centroids(ex: &mut Executor, idx_oid: Oid, n_lists: u32, is_bit: bool) -> Result<Vec<Elem>> {
    let mut centroids = Vec::with_capacity(n_lists as usize);
    for i in 0..n_lists {
        if let Some(bytes) = ex.txn().get(&centroid_key(idx_oid, i))? {
            centroids.push(Elem::decode_bytes(&bytes, is_bit)?);
        }
    }
    Ok(centroids)
}

pub(super) fn ivfflat_insert_elem(
    ex: &mut Executor,
    idx_oid: Oid,
    info: VectorIndexInfo,
    rowid: u64,
    elem: Elem,
) -> Result<()> {
    let is_bit = info.metric.is_bit();
    // Idempotent replace if already indexed.
    ivfflat_delete_id(ex, idx_oid, rowid)?;
    let encoded = elem.encode_bytes()?;
    let lists = u32::try_from(info.lists).map_err(|_| {
        PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "IVFFlat list count exceeds u32 limit")
    })?;
    let Some(mut meta) = load_ivfflat_meta(ex, idx_oid)? else {
        let meta = IvfflatMeta {
            lists,
            metric: metric_to_u8(info.metric),
            n_lists: 1,
            count: 1,
        };
        ex.txn().put(&centroid_key(idx_oid, 0), &encoded)?;
        ex.txn().put(&list_entry_key(idx_oid, 0, rowid), &encoded)?;
        ex.txn().put(&rev_key(idx_oid, rowid), &0u32.to_be_bytes())?;
        ex.txn().put(&meta_key(idx_oid), &meta.encode())?;
        return Ok(());
    };
    let centroids = load_centroids(ex, idx_oid, meta.n_lists, is_bit)?;
    let list_id = if centroids.is_empty() {
        ex.txn().put(&centroid_key(idx_oid, 0), &encoded)?;
        meta.n_lists = 1;
        0
    } else {
        nearest_centroid(info.metric, &centroids, &elem)?
    };
    ex.txn().put(&list_entry_key(idx_oid, list_id, rowid), &encoded)?;
    ex.txn().put(&rev_key(idx_oid, rowid), &list_id.to_be_bytes())?;
    meta.count = meta.count.saturating_add(1);
    ex.txn().put(&meta_key(idx_oid), &meta.encode())
}

pub(super) fn ivfflat_delete_id(ex: &mut Executor, idx_oid: Oid, rowid: u64) -> Result<()> {
    let rk = rev_key(idx_oid, rowid);
    let Some(list_bytes) = ex.txn().get(&rk)? else {
        return Ok(());
    };
    if list_bytes.len() == 4 {
        let list_id = u32::from_be_bytes([list_bytes[0], list_bytes[1], list_bytes[2], list_bytes[3]]);
        ex.txn().delete(&list_entry_key(idx_oid, list_id, rowid))?;
    }
    ex.txn().delete(&rk)?;
    if let Some(mut meta) = load_ivfflat_meta(ex, idx_oid)? {
        meta.count = meta.count.saturating_sub(1);
        ex.txn().put(&meta_key(idx_oid), &meta.encode())?;
    }
    Ok(())
}

pub(super) fn ivfflat_build_from_rows(
    ex: &mut Executor,
    idx_oid: Oid,
    info: VectorIndexInfo,
    rows: &[(u64, Elem)],
) -> Result<u64> {
    let lists = u32::try_from(info.lists).map_err(|_| {
        PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "IVFFlat list count exceeds u32 limit")
    })?;
    if rows.is_empty() {
        let meta = IvfflatMeta {
            lists,
            metric: metric_to_u8(info.metric),
            n_lists: 0,
            count: 0,
        };
        ex.txn().put(&meta_key(idx_oid), &meta.encode())?;
        return Ok(0);
    }
    let k = info.lists.min(rows.len()).max(1);
    let mut rng = 0xD1B5_4A32_D192_ED03u64;

    // Deterministic k-means++ centroid seeding.
    let mut centroids: Vec<Elem> = Vec::with_capacity(k);
    let first = (next_rand_u64(&mut rng) as usize) % rows.len();
    centroids.push(rows[first].1.clone());
    while centroids.len() < k {
        let mut dists = Vec::with_capacity(rows.len());
        let mut total = 0.0f64;
        for (_, v) in rows {
            let mut min_d = f64::INFINITY;
            for c in &centroids {
                let d = elem_distance(info.metric, v, c);
                if d < min_d {
                    min_d = d;
                }
            }
            let w = if min_d.is_finite() && min_d > 0.0 { min_d } else { 0.0 };
            dists.push(w);
            total += w;
        }
        let chosen = if total == 0.0 {
            (next_rand_u64(&mut rng) as usize) % rows.len()
        } else {
            let mut target = rand_unit_f64(&mut rng) * total;
            let mut idx = rows.len() - 1;
            for (i, &w) in dists.iter().enumerate() {
                target -= w;
                if target <= 0.0 {
                    idx = i;
                    break;
                }
            }
            idx
        };
        centroids.push(rows[chosen].1.clone());
    }

    // Lloyd iterations (mean for dense vectors, majority-vote bit centroid for binary vectors).
    let mut assign = vec![0u32; rows.len()];
    match &rows[0].1 {
        Elem::Dense(first_v) => {
            let dim = first_v.len();
            for _ in 0..MAX_LLOYD_ITERS {
                let mut changed = false;
                let mut sums = vec![vec![0.0f64; dim]; k];
                let mut counts = vec![0usize; k];
                for (i, (_, el)) in rows.iter().enumerate() {
                    let Elem::Dense(v) = el else { continue };
                    if v.len() != dim {
                        continue;
                    }
                    let cid = nearest_centroid(info.metric, &centroids, el)?;
                    if assign[i] != cid {
                        assign[i] = cid;
                        changed = true;
                    }
                    counts[cid as usize] += 1;
                    for (s, &x) in sums[cid as usize].iter_mut().zip(v.iter()) {
                        *s += f64::from(x);
                    }
                }
                for c in 0..k {
                    if counts[c] > 0 {
                        let inv = 1.0 / (counts[c] as f64);
                        if let Elem::Dense(dst_v) = &mut centroids[c] {
                            for (dst, &s) in dst_v.iter_mut().zip(sums[c].iter()) {
                                *dst = (s * inv) as f32;
                            }
                        }
                    }
                }
                if !changed {
                    break;
                }
            }
        }
        Elem::Sparse(first_sp) => {
            let dim = first_sp.dim;
            for _ in 0..MAX_LLOYD_ITERS {
                let mut changed = false;
                let mut sums: Vec<BTreeMap<i32, f64>> = vec![BTreeMap::new(); k];
                let mut counts = vec![0usize; k];
                for (i, (_, el)) in rows.iter().enumerate() {
                    let Elem::Sparse(sp) = el else { continue };
                    if sp.dim != dim {
                        continue;
                    }
                    let cid = nearest_centroid(info.metric, &centroids, el)?;
                    if assign[i] != cid {
                        assign[i] = cid;
                        changed = true;
                    }
                    counts[cid as usize] += 1;
                    let map = &mut sums[cid as usize];
                    for (&idx, &val) in sp.indices.iter().zip(sp.values.iter()) {
                        *map.entry(idx).or_insert(0.0) += f64::from(val);
                    }
                }
                for c in 0..k {
                    if counts[c] > 0 {
                        let inv = 1.0 / (counts[c] as f64);
                        let mut indices = Vec::with_capacity(sums[c].len());
                        let mut values = Vec::with_capacity(sums[c].len());
                        for (&idx, &s) in &sums[c] {
                            let v = (s * inv) as f32;
                            if v != 0.0 && v.is_finite() {
                                indices.push(idx);
                                values.push(v);
                            }
                        }
                        centroids[c] = Elem::Sparse(Sparsevec { dim, indices, values });
                    }
                }
                if !changed {
                    break;
                }
            }
        }
        Elem::Bits { bit_len, .. } => {
            let blen = *bit_len;
            let nbytes = (blen as usize).div_ceil(8);
            for _ in 0..MAX_LLOYD_ITERS {
                let mut changed = false;
                let mut bit_counts = vec![vec![0usize; blen as usize]; k];
                let mut counts = vec![0usize; k];
                for (i, (_, el)) in rows.iter().enumerate() {
                    let Elem::Bits { bit_len: rl, bytes } = el else { continue };
                    if *rl != blen || bytes.len() < nbytes {
                        continue;
                    }
                    let cid = nearest_centroid(info.metric, &centroids, el)?;
                    if assign[i] != cid {
                        assign[i] = cid;
                        changed = true;
                    }
                    counts[cid as usize] += 1;
                    let cc = &mut bit_counts[cid as usize];
                    for b in 0..blen as usize {
                        if bytes[b / 8] & (0x80 >> (b % 8)) != 0 {
                            cc[b] += 1;
                        }
                    }
                }
                for c in 0..k {
                    if counts[c] > 0 {
                        let mut next_bytes = vec![0u8; nbytes];
                        let total = counts[c];
                        for b in 0..blen as usize {
                            if bit_counts[c][b] * 2 > total {
                                next_bytes[b / 8] |= 0x80 >> (b % 8);
                            }
                        }
                        mask_trailing_bits(blen, &mut next_bytes);
                        centroids[c] = Elem::Bits { bit_len: blen, bytes: next_bytes };
                    }
                }
                if !changed {
                    break;
                }
            }
        }
    }

    for (i, c) in centroids.iter().enumerate() {
        let list_id = u32::try_from(i).map_err(|_| {
            PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "IVFFlat centroid index exceeds u32 limit")
        })?;
        ex.txn().put(&centroid_key(idx_oid, list_id), &c.encode_bytes()?)?;
    }
    for (i, &(rowid, ref v)) in rows.iter().enumerate() {
        let list_id = assign[i];
        ex.txn().put(&list_entry_key(idx_oid, list_id, rowid), &v.encode_bytes()?)?;
        ex.txn().put(&rev_key(idx_oid, rowid), &list_id.to_be_bytes())?;
    }
    let n_lists = u32::try_from(k).map_err(|_| {
        PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "IVFFlat list count exceeds u32 limit")
    })?;
    let meta = IvfflatMeta {
        lists,
        metric: metric_to_u8(info.metric),
        n_lists,
        count: rows.len() as u64,
    };
    ex.txn().put(&meta_key(idx_oid), &meta.encode())?;
    Ok(rows.len() as u64)
}

/// Stateful IVFFlat search supporting `ivfflat.probes`, `ivfflat.max_probes`, and
/// `ivfflat.iterative_scan` (`off` / `relaxed_order` / `strict_order`).
pub struct IvfflatSearch {
    idx_oid: Oid,
    metric: VectorMetric,
    q_elem: Elem,
    mode: IterativeScan,
    probes: usize,
    max_probes_guc: Option<usize>,
    ranked_lists: Vec<u32>,
    next_rank: usize,
    max_probes: usize,
    batch_lists: usize,
    last_batch_dists: HashMap<u64, f64>,
    emitted_watermark: Option<f64>,
    initialized: bool,
    exhausted: bool,
    scanned: usize,
}

impl IvfflatSearch {
    pub fn new_elem(ex: &Executor, idx_oid: Oid, info: VectorIndexInfo, q_elem: Elem) -> Self {
        let probes = ex
            .se()
            .guc
            .get("ivfflat.probes")
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(DEFAULT_IVFFLAT_PROBES)
            .max(1);
        let max_probes_guc = ex
            .se()
            .guc
            .get("ivfflat.max_probes")
            .and_then(|v| v.trim().parse::<usize>().ok())
            .map(|v| v.max(1));
        let mode = IterativeScan::from_guc(ex.se().guc.get("ivfflat.iterative_scan").as_deref());
        Self {
            idx_oid,
            metric: info.metric,
            q_elem,
            mode,
            probes,
            max_probes_guc,
            ranked_lists: Vec::new(),
            next_rank: 0,
            max_probes: 0,
            batch_lists: probes,
            last_batch_dists: HashMap::new(),
            emitted_watermark: None,
            initialized: false,
            exhausted: false,
            scanned: 0,
        }
    }

    /// Record that `rowid` passed downstream filters so `strict_order` enforces monotonic
    /// non-decreasing distances across expanded centroid batches without letting filtered-out rows
    /// raise the watermark.
    pub fn note_emitted(&mut self, rowid: u64) {
        if self.mode == IterativeScan::StrictOrder
            && let Some(&d) = self.last_batch_dists.get(&rowid) {
                self.emitted_watermark = Some(self.emitted_watermark.map_or(d, |w| w.max(d)));
            }
    }

    fn init(&mut self, ex: &mut Executor) -> Result<()> {
        self.initialized = true;
        let is_bit = self.metric.is_bit();
        let Some(meta) = load_ivfflat_meta(ex, self.idx_oid)? else {
            self.exhausted = true;
            return Ok(());
        };
        if meta.n_lists == 0 {
            self.exhausted = true;
            return Ok(());
        }
        let n_lists = meta.n_lists as usize;
        let probes = self.probes.clamp(1, n_lists);
        self.probes = probes;
        self.batch_lists = probes;
        self.max_probes = if self.mode == IterativeScan::Off {
            probes
        } else {
            self.max_probes_guc.unwrap_or(n_lists).clamp(probes, n_lists)
        };

        let centroids = load_centroids(ex, self.idx_oid, meta.n_lists, is_bit)?;
        let mut ranked: Vec<(f64, u32)> = Vec::with_capacity(centroids.len());
        for (i, c) in centroids.iter().enumerate() {
            let list_id = u32::try_from(i).map_err(|_| {
                PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "IVFFlat centroid index exceeds u32 limit")
            })?;
            ranked.push((elem_distance(self.metric, &self.q_elem, c), list_id));
        }
        ranked.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        self.ranked_lists = ranked.into_iter().map(|(_, id)| id).collect();
        if self.ranked_lists.is_empty() {
            self.exhausted = true;
        }
        Ok(())
    }

    /// Return the next batch of candidate rowids sorted ascending by `(distance, rowid)`.
    /// Returns an empty `Vec` once `ivfflat.probes` (when `iterative_scan = off`),
    /// `ivfflat.max_probes`, or `MAX_SCAN_TUPLES` is reached.
    pub fn next_batch(&mut self, ex: &mut Executor) -> Result<Vec<u64>> {
        if self.exhausted {
            return Ok(Vec::new());
        }
        if !self.initialized {
            self.init(ex)?;
            if self.exhausted {
                return Ok(Vec::new());
            }
        }
        let limit_lists = self.max_probes.min(self.ranked_lists.len());
        if self.next_rank >= limit_lists || self.scanned >= MAX_SCAN_TUPLES {
            self.exhausted = true;
            return Ok(Vec::new());
        }
        let is_bit = self.metric.is_bit();
        let start_rank = self.next_rank;
        let end_rank = start_rank.saturating_add(self.batch_lists).min(limit_lists);
        self.next_rank = end_rank;
        // Double step size on subsequent expansions to avoid many tiny scans under selective WHERE/RLS.
        if self.mode != IterativeScan::Off {
            self.batch_lists = self.batch_lists.saturating_mul(2).max(1);
        }

        let mut found: Vec<(f64, u64)> = Vec::new();
        for &list_id in &self.ranked_lists[start_rank..end_rank] {
            let lp = list_prefix(self.idx_oid, list_id);
            let upper = prefix_upper_bound(&lp);
            let upper_b = upper.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
            let mut after: Option<Vec<u8>> = None;
            loop {
                let start = match &after {
                    Some(k) => Bound::Excluded(k.as_slice()),
                    None => Bound::Included(lp.as_slice()),
                };
                let batch = kv_scan_vec(&*ex.txn(), start, upper_b, 256)?;
                if batch.is_empty() {
                    break;
                }
                for (k, v) in &batch {
                    if k.len() == 17 {
                        let rowid = u64::from_be_bytes([
                            k[9], k[10], k[11], k[12], k[13], k[14], k[15], k[16],
                        ]);
                        let elem = Elem::decode_bytes(v, is_bit)?;
                        let d = elem_distance(self.metric, &self.q_elem, &elem);
                        if self.mode == IterativeScan::StrictOrder
                            && let Some(wm) = self.emitted_watermark
                                && d < wm {
                                    continue;
                                }
                        found.push((d, rowid));
                    }
                }
                after = batch.last().map(|(k, _)| k.clone());
            }
        }
        self.scanned = self.scanned.saturating_add(found.len());
        if self.mode == IterativeScan::Off
            || self.next_rank >= limit_lists
            || self.scanned >= MAX_SCAN_TUPLES
        {
            self.exhausted = true;
        }
        found.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        if self.mode == IterativeScan::StrictOrder {
            self.last_batch_dists.clear();
            self.last_batch_dists.reserve(found.len());
            for &(d, id) in &found {
                self.last_batch_dists.insert(id, d);
            }
        }
        Ok(found.into_iter().map(|(_, id)| id).collect())
    }
}

pub fn ivfflat_search(
    ex: &mut Executor,
    idx_oid: Oid,
    info: VectorIndexInfo,
    query: &[f32],
) -> Result<Vec<u64>> {
    let q_elem = elem_from_query_f32(info.metric, query)?;
    let mut search = IvfflatSearch::new_elem(ex, idx_oid, info, q_elem);
    search.next_batch(ex)
}
