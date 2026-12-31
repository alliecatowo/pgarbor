//! Snapshot CSR HNSW graph loader and `build_from_txn` helpers.

use std::collections::HashMap;
use std::ops::Bound;

use pgarbor_catalog::index_am::VectorMetric;
use pgarbor_common::kv::prefix_upper_bound;
use pgarbor_common::{Oid, PgError, Result, SqlState};

fn len_u32(len: usize, what: &str) -> Result<u32> {
    u32::try_from(len).map_err(|_| {
        PgError::new(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!("HNSW cache {what} exceeds u32 limit"),
        )
    })
}

use super::cache::{CachedHnswGraph, HNSW_CACHE_MAX_NODES};
use super::codec::{meta_key, node_prefix, Elem, SPARSE_ELEM_TAG};
use super::meta::HnswMeta;
use super::query::{raw_dense_parts, split_hnsw_node_raw};
use super::{kv_scan_vec, Executor};

struct RawNodeAccum {
    metric: VectorMetric,
    is_bit: bool,
    cap: usize,
    rowids: Vec<u64>,
    rowid_to_idx: HashMap<u64, u32>,
    flat_dim: usize,
    flat_ok: bool,
    flat_f32: Vec<f32>,
    is_zero: Vec<bool>,
    fallback_elems: Vec<Elem>,
    l0_offsets: Vec<u32>,
    l0_raw_edges: Vec<u64>,
    upper_slot: Vec<u32>,
    upper_raw: Vec<Vec<Vec<u64>>>,
}

fn decode_raw_edge_list(layers_buf: &[u8], pos: &mut usize, out: &mut Vec<u64>) -> Result<()> {
    if *pos + 4 > layers_buf.len() {
        return Err(PgError::internal("truncated HNSW neighbor header"));
    }
    let cnt = u32::from_le_bytes([
        layers_buf[*pos],
        layers_buf[*pos + 1],
        layers_buf[*pos + 2],
        layers_buf[*pos + 3],
    ]) as usize;
    *pos += 4;
    let bytes = cnt.checked_mul(8).ok_or_else(|| PgError::internal("HNSW neighbor overflow"))?;
    if *pos + bytes > layers_buf.len() {
        return Err(PgError::internal("truncated HNSW neighbors"));
    }
    for chunk in layers_buf[*pos..*pos + bytes].chunks_exact(8) {
        out.push(u64::from_le_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]));
    }
    *pos += bytes;
    Ok(())
}

impl RawNodeAccum {
    fn new(metric: VectorMetric, cap: usize) -> Self {
        let is_bit = metric.is_bit();
        let mut l0_offsets = Vec::with_capacity(cap + 1);
        l0_offsets.push(0);
        Self {
            metric,
            is_bit,
            cap,
            rowids: Vec::with_capacity(cap),
            rowid_to_idx: HashMap::with_capacity(cap),
            flat_dim: 0,
            flat_ok: !is_bit,
            flat_f32: Vec::new(),
            is_zero: Vec::new(),
            fallback_elems: Vec::new(),
            l0_offsets,
            l0_raw_edges: Vec::with_capacity(cap.saturating_mul(24)),
            upper_slot: Vec::with_capacity(cap),
            upper_raw: Vec::new(),
        }
    }

    fn push_payload(&mut self, payload: &[u8]) -> Result<bool> {
        if !self.flat_ok {
            self.fallback_elems.push(Elem::decode_bytes(payload, self.is_bit)?);
            return Ok(true);
        }
        if payload.len() >= 4
            && u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]) == SPARSE_ELEM_TAG
        {
            if self.flat_dim > 0 {
                // Mixed dense and sparse encountered: bail out to uncached cleanly.
                return Ok(false);
            }
            self.flat_ok = false;
            self.fallback_elems.reserve(self.cap);
            self.fallback_elems.push(Elem::decode_bytes(payload, false)?);
            return Ok(true);
        }
        let Some((dim, data)) = raw_dense_parts(payload) else {
            return Err(PgError::internal("corrupt dense HNSW node payload"));
        };
        if dim > 0 && (self.flat_dim == 0 || dim == self.flat_dim) {
            if self.flat_dim == 0 {
                self.flat_dim = dim;
                if let Some(total) = self.cap.checked_mul(dim) {
                    self.flat_f32.reserve(total);
                }
                if self.metric == VectorMetric::Cosine {
                    self.is_zero.reserve(self.cap);
                }
            }
            let base = self.flat_f32.len();
            self.flat_f32.reserve(dim);
            let mut norm_sq = 0.0f64;
            for chunk in data.chunks_exact(4) {
                let val = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                self.flat_f32.push(val);
                if self.metric == VectorMetric::Cosine {
                    norm_sq += f64::from(val) * f64::from(val);
                }
            }
            if self.metric == VectorMetric::Cosine {
                let norm = norm_sq.sqrt();
                if norm > 0.0 && norm.is_finite() {
                    let inv = 1.0 / norm;
                    for slot in &mut self.flat_f32[base..base + dim] {
                        *slot = (f64::from(*slot) * inv) as f32;
                    }
                    self.is_zero.push(false);
                } else {
                    for slot in &mut self.flat_f32[base..base + dim] {
                        *slot = 0.0;
                    }
                    self.is_zero.push(true);
                }
            }
            return Ok(true);
        }
        // Mixed dimension encountered: materialize prior rows into fallback_elems.
        self.flat_ok = false;
        if self.flat_dim > 0 {
            self.fallback_elems.reserve(self.cap);
            // Re-decode from current node onwards isn't enough; abort flat path cleanly.
            // Caller treats mixed-dim dense cache build as uncached.
            return Ok(false);
        }
        Ok(true)
    }

    fn push_layers(&mut self, layers_buf: &[u8]) -> Result<()> {
        if layers_buf.len() < 4 {
            return Err(PgError::internal("truncated HNSW node layers"));
        }
        let n_layers = u32::from_le_bytes([
            layers_buf[0], layers_buf[1], layers_buf[2], layers_buf[3],
        ]) as usize;
        let mut pos = 4usize;
        if n_layers > 0 {
            decode_raw_edge_list(layers_buf, &mut pos, &mut self.l0_raw_edges)?;
        }
        self.l0_offsets.push(len_u32(self.l0_raw_edges.len(), "layer-0 edge count")?);

        if n_layers > 1 {
            let mut u_layers = Vec::with_capacity(n_layers - 1);
            for _ in 1..n_layers {
                let mut mapped = Vec::new();
                decode_raw_edge_list(layers_buf, &mut pos, &mut mapped)?;
                u_layers.push(mapped);
            }
            let slot = len_u32(self.upper_raw.len(), "upper node slot")?;
            if slot == u32::MAX {
                return Err(PgError::new(
                    SqlState::PROGRAM_LIMIT_EXCEEDED,
                    "HNSW cache upper node slot exceeds u32 limit",
                ));
            }
            self.upper_slot.push(slot);
            self.upper_raw.push(u_layers);
        } else {
            self.upper_slot.push(u32::MAX);
        }
        Ok(())
    }

    fn push_entry(&mut self, k: &[u8], v: &[u8]) -> Result<bool> {
        if k.len() != 13 {
            return Ok(true);
        }
        if self.rowids.len() >= HNSW_CACHE_MAX_NODES {
            return Ok(false);
        }
        let rowid = u64::from_be_bytes([k[5], k[6], k[7], k[8], k[9], k[10], k[11], k[12]]);
        let (payload, layers_buf) = split_hnsw_node_raw(v, self.is_bit)?;
        let idx = len_u32(self.rowids.len(), "node count")?;
        if !self.push_payload(payload)? {
            return Ok(false);
        }
        self.push_layers(layers_buf)?;
        self.rowids.push(rowid);
        self.rowid_to_idx.insert(rowid, idx);
        Ok(true)
    }

    fn finalize(self, max_level: u32, ep_rowid: u64) -> Result<Option<CachedHnswGraph>> {
        let Some(&entry_idx_u32) = self.rowid_to_idx.get(&ep_rowid) else {
            return Ok(None);
        };
        let (new_offsets, l0_edges, upper_nodes) = remap_csr_edges(
            self.rowids.len(),
            &self.rowid_to_idx,
            &self.l0_offsets,
            &self.l0_raw_edges,
            &self.upper_raw,
        )?;
        let approx_bytes = self.estimate_bytes(&new_offsets, &l0_edges, &upper_nodes);
        Ok(Some(CachedHnswGraph {
            metric: self.metric,
            entry_idx: entry_idx_u32 as usize,
            max_level,
            rowids: self.rowids,
            flat_dim: if self.flat_ok { self.flat_dim } else { 0 },
            flat_f32: self.flat_f32,
            is_zero: self.is_zero,
            fallback_elems: self.fallback_elems,
            l0_offsets: new_offsets,
            l0_edges,
            upper_slot: self.upper_slot,
            upper_nodes,
            approx_bytes,
        }))
    }

    fn estimate_bytes(
        &self,
        new_offsets: &[u32],
        l0_edges: &[u32],
        upper_nodes: &[Vec<Vec<u32>>],
    ) -> usize {
        let upper_bytes: usize = upper_nodes
            .iter()
            .map(|ls| {
                std::mem::size_of::<Vec<Vec<u32>>>()
                    + ls.iter().map(|l| std::mem::size_of::<Vec<u32>>() + l.len() * 4).sum::<usize>()
            })
            .sum();
        let fallback_bytes: usize = self
            .fallback_elems
            .iter()
            .map(|e| match e {
                Elem::Dense(v) => std::mem::size_of::<Elem>() + v.len() * 4,
                Elem::Sparse(sp) => std::mem::size_of::<Elem>() + sp.indices.len() * 8,
                Elem::Bits { bytes, .. } => std::mem::size_of::<Elem>() + bytes.len(),
            })
            .sum();
        self.rowids.len() * 8
            + self.flat_f32.len() * 4
            + self.is_zero.len()
            + fallback_bytes
            + new_offsets.len() * 4
            + l0_edges.len() * 4
            + self.upper_slot.len() * 4
            + upper_bytes
    }
}

type RemappedCsr = (Vec<u32>, Vec<u32>, Vec<Vec<Vec<u32>>>);

fn remap_csr_edges(
    n: usize,
    rowid_to_idx: &HashMap<u64, u32>,
    l0_offsets: &[u32],
    l0_raw_edges: &[u64],
    upper_raw: &[Vec<Vec<u64>>],
) -> Result<RemappedCsr> {
    // Remap raw rowid adjacency lists to dense u32 indices in CSR form.
    let mut l0_edges = Vec::with_capacity(l0_raw_edges.len());
    let mut new_offsets = Vec::with_capacity(n + 1);
    new_offsets.push(0);
    for i in 0..n {
        let s = l0_offsets[i] as usize;
        let e = l0_offsets[i + 1] as usize;
        for &nb_rowid in &l0_raw_edges[s..e] {
            if let Some(&nb_idx) = rowid_to_idx.get(&nb_rowid) {
                l0_edges.push(nb_idx);
            }
        }
        new_offsets.push(len_u32(l0_edges.len(), "layer-0 CSR edge offset")?);
    }
    let mut upper_nodes = Vec::with_capacity(upper_raw.len());
    for layers in upper_raw {
        let mut u_layers = Vec::with_capacity(layers.len());
        for layer in layers {
            let mut mapped = Vec::with_capacity(layer.len());
            for &nb_rowid in layer {
                if let Some(&nb_idx) = rowid_to_idx.get(&nb_rowid) {
                    mapped.push(nb_idx);
                }
            }
            u_layers.push(mapped);
        }
        upper_nodes.push(u_layers);
    }
    Ok((new_offsets, l0_edges, upper_nodes))
}


impl CachedHnswGraph {
    pub(super) fn build_from_txn(
        ex: &mut Executor,
        idx_oid: Oid,
        metric: VectorMetric,
    ) -> Result<Option<Self>> {
        let Some(meta_bytes) = ex.txn().get(&meta_key(idx_oid))? else {
            return Ok(None);
        };
        let meta = HnswMeta::decode(&meta_bytes)?;
        let Some(ep_rowid) = meta.entry_point else {
            return Ok(None);
        };
        let cap = meta.count as usize;
        if cap > HNSW_CACHE_MAX_NODES {
            return Ok(None);
        }

        let prefix = node_prefix(idx_oid);
        let Some(upper) = prefix_upper_bound(&prefix) else {
            return Ok(None);
        };

        let mut accum = RawNodeAccum::new(metric, cap);
        let mut too_large = false;
        let mut decode_err: Option<PgError> = None;

        let direct = ex.txn().visit_prefix_raw(&prefix, &upper, &mut |k, v| {
            match accum.push_entry(k, v) {
                Ok(true) => Ok(true),
                Ok(false) => {
                    too_large = true;
                    Ok(false)
                }
                Err(e) => {
                    decode_err = Some(e);
                    Ok(false)
                }
            }
        })?;
        if let Some(e) = decode_err {
            return Err(e);
        }
        if !direct {
            let upper_b = Bound::Excluded(upper.as_slice());
            let mut after: Option<Vec<u8>> = None;
            loop {
                let start = match &after {
                    Some(k) => Bound::Excluded(k.as_slice()),
                    None => Bound::Included(prefix.as_slice()),
                };
                let batch = kv_scan_vec(&*ex.txn(), start, upper_b, 512)?;
                if batch.is_empty() {
                    break;
                }
                for (k, v) in &batch {
                    if !accum.push_entry(k, v)? {
                        too_large = true;
                        break;
                    }
                }
                if too_large {
                    break;
                }
                after = batch.last().map(|(k, _)| k.clone());
            }
        }
        if too_large || accum.rowids.is_empty() {
            return Ok(None);
        }
        accum.finalize(meta.max_level, ep_rowid)
    }
}
