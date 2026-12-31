//! Persistent KV-backed `pgvector` HNSW and IVFFlat indexes.
//!
//! All graph nodes, centroids, and posting lists live inside the index's own KV keyspace
//! (`index_key::index_prefix(idx.oid)`), using `KvRead`/`KvWrite` exclusively. That gives:
//! - Zero-copy CoW branching (`CREATE BRANCH`) for vector indexes automatically.
//! - Full MVCC snapshot consistency and transactional rollback.
//! - Synchronous execution compatible with `wasm32-unknown-unknown`.

#[path = "vector_index_cache.rs"]
mod cache;
#[path = "vector_index_cache_build.rs"]
mod cache_build;
#[path = "vector_index_codec.rs"]
mod codec;
#[path = "vector_index_hnsw_batch.rs"]
mod hnsw_batch;
#[path = "vector_index_hnsw_build.rs"]
mod hnsw_build;
#[path = "vector_index_hnsw_prune.rs"]
mod hnsw_prune;
#[path = "vector_index_hnsw_mem.rs"]
mod hnsw_mem;
#[path = "vector_index_hnsw_search.rs"]
mod hnsw_search;
#[path = "vector_index_hnsw_write.rs"]
mod hnsw_write;
#[path = "vector_index_ivfflat.rs"]
mod ivfflat;
#[path = "vector_index_meta.rs"]
mod meta;
#[path = "vector_index_query.rs"]
mod query;
#[path = "vector_index_simd.rs"]
mod simd;

use std::ops::Bound;

use pgarbor_catalog::index_am::{self, VectorAm, VectorMetric};
use pgarbor_common::kv::prefix_upper_bound;
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::contrib::vector::decode_index_vector;
use pgarbor_types::Datum;

use crate::eval::eval;
use crate::index_key;
use crate::rowstore::HeapCursor;
use crate::runtime::Executor;
use crate::tabledesc::{IndexDesc, TableDesc};
use crate::txn::kv_scan_vec;

pub use cache::invalidate_node_cache;
pub use codec::Elem;
pub use hnsw_search::HnswSearch;
pub use ivfflat::{ivfflat_search, IvfflatSearch};

use codec::{decode_text_elem, elem_from_query_f32, mask_trailing_bits, pack_bits_to_f32};
use hnsw_write::{hnsw_build_from_rows, hnsw_delete_id, hnsw_insert_elem};
use ivfflat::{ivfflat_build_from_rows, ivfflat_delete_id, ivfflat_insert_elem};
use meta::{clear_prefix, extract_row_elem};

#[cfg(test)]
use cache::{
    f32_to_ord_key, search_cached_flat_f32, CachedFlatQuery, CachedHnswGraph, MaxDistF32,
    MinDistF32,
};
#[cfg(test)]
use codec::{meta_key, node_key, rand_unit_f64};
#[cfg(test)]
use hnsw_build::{
    add_reverse_edge_l0_f32, push_u32_offset, L0AdjMut, ReverseEdgeF32, ReverseEdgeScratch,
};
#[cfg(test)]
use hnsw_mem::{
    hnsw_search_layer_greedy_idx, hnsw_search_layer_idx, metric_dist_f32, row_slice,
    search_layer0_f32, search_upper_greedy_f32, search_upper_layer_f32,
    select_neighbors_forward_f32, select_neighbors_heuristic_idx, BeamScratchF32, BeamScratchIdx,
    FlatL0Graph, FlatUpperGraph, FlatVecs, LayerEntryF32, LayerEntryIdx, MemVecStore,
    SelectScratchF32, METRIC_COSINE, METRIC_IP, METRIC_L1, METRIC_L2,
};
#[cfg(test)]
use hnsw_write::encode_hnsw_node_into;
#[cfg(test)]
use meta::{random_level, HnswMeta, MinDist};
#[cfg(test)]
use pgarbor_common::Oid;
#[cfg(test)]
use pgarbor_types::contrib::vector::{dense_cosine_distance, dense_dot, dense_l1, dense_l2_squared};
#[cfg(test)]
use simd::{
    fast_dot_f32, fast_dot_f32_scalar, fast_l1_f32, fast_l1_f32_scalar, fast_l2_sq_f32,
    fast_l2_sq_f32_scalar,
};
#[cfg(test)]
use std::collections::BinaryHeap;

const TAG_META: u8 = b'M';
const TAG_NODE: u8 = b'N';
const TAG_CENTROID: u8 = b'C';
const TAG_LIST: u8 = b'L';
const TAG_REV: u8 = b'R';

const DEFAULT_HNSW_M: usize = 16;
const DEFAULT_HNSW_EF_CONSTRUCTION: usize = 64;
const DEFAULT_HNSW_EF_SEARCH: usize = 40;
const DEFAULT_IVFFLAT_LISTS: usize = 100;
const DEFAULT_IVFFLAT_PROBES: usize = 1;
const MAX_SCAN_TUPLES: usize = 20_000;
const MAX_LLOYD_ITERS: usize = 10;

/// Iterative scan mode matching `pgvector 0.8` `hnsw.iterative_scan`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IterativeScan {
    Off,
    RelaxedOrder,
    StrictOrder,
}

impl IterativeScan {
    fn from_guc(s: Option<&str>) -> Self {
        match s.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            Some("relaxed_order") => Self::RelaxedOrder,
            Some("strict_order") => Self::StrictOrder,
            _ => Self::Off,
        }
    }
}

/// Information describing a `pgvector` index.
#[derive(Clone, Copy, Debug)]
pub struct VectorIndexInfo {
    pub am: VectorAm,
    pub metric: VectorMetric,
    pub m: usize,
    pub ef_construction: usize,
    pub lists: usize,
    pub quant: crate::vector_sq8::HnswQuantOptions,
}

/// Return `Some(VectorIndexInfo)` if `idx` is an `hnsw` or `ivfflat` vector index.
pub fn info(ex: &Executor, idx: &IndexDesc) -> Option<VectorIndexInfo> {
    let env = &ex.cx.se.env;
    let cat_idx = env.snapshot().index(idx.oid)?;
    let am = index_am::vector_am_of(env, cat_idx.user_am)?;
    let opclass = cat_idx.key_columns().first()?.opclass;
    let metric = index_am::vector_metric_of(env, opclass)?;
    let m_raw = index_am::int_option(&cat_idx.options, "m", DEFAULT_HNSW_M as i64);
    let ef_raw = index_am::int_option(&cat_idx.options, "ef_construction", DEFAULT_HNSW_EF_CONSTRUCTION as i64);
    let lists_raw = index_am::int_option(&cat_idx.options, "lists", DEFAULT_IVFFLAT_LISTS as i64);
    let m = usize::try_from(m_raw.clamp(2, 100)).unwrap_or(DEFAULT_HNSW_M);
    let ef_construction =
        usize::try_from(ef_raw.clamp(4, 1000)).unwrap_or(DEFAULT_HNSW_EF_CONSTRUCTION).max(2 * m);
    let lists = usize::try_from(lists_raw.clamp(1, 32_768)).unwrap_or(DEFAULT_IVFFLAT_LISTS);
    let quant = crate::vector_sq8::HnswQuantOptions::from_options(&cat_idx.options);
    Some(VectorIndexInfo { am, metric, m, ef_construction, lists, quant })
}

fn validate_build_options(ex: &Executor, idx: &IndexDesc, am: VectorAm) -> Result<()> {
    let env = &ex.cx.se.env;
    let snap = env.snapshot();
    let Some(cat_idx) = snap.index(idx.oid) else {
        return Ok(());
    };
    let opts = cat_idx.options.as_slice();
    if opts.is_empty() {
        return Ok(());
    }
    index_am::validate_vector_options(am, opts).map(|_| ()).map_err(|e| {
        if e.sqlstate == SqlState::INVALID_PARAMETER_VALUE {
            e
        } else {
            PgError::new(SqlState::INVALID_PARAMETER_VALUE, e.message.clone())
        }
    })?;
    let quant = crate::vector_sq8::HnswQuantOptions::from_options(opts);
    if quant.is_sq8()
        && let Some(opclass) = cat_idx.key_columns().first().map(|c| c.opclass)
        && let Some(metric) = index_am::vector_metric_of(env, opclass)
        && !matches!(metric, VectorMetric::L2 | VectorMetric::Cosine | VectorMetric::InnerProduct)
    {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("quantization = 'sq8' is not supported for {metric:?} opclass"),
        ));
    }
    Ok(())
}

/// Whether `vector_index` manages `idx`.
pub fn handles(ex: &Executor, idx: &IndexDesc) -> bool {
    let env = &ex.cx.se.env;
    env.snapshot()
        .index(idx.oid)
        .is_some_and(|ci| index_am::vector_am_of(env, ci.user_am).is_some())
}

// ---------------------------------------------------------------------------------------------
// Public executor hooks
// ---------------------------------------------------------------------------------------------

pub fn insert(ex: &mut Executor, idx: &IndexDesc, rowid: u64, row: &[Datum]) -> Result<()> {
    let Some(vi) = info(ex, idx) else {
        return Ok(());
    };
    let Some(elem) = extract_row_elem(ex, idx, vi.metric, row)? else {
        return Ok(());
    };
    match vi.am {
        VectorAm::Hnsw => hnsw_insert_elem(ex, idx.oid, vi, rowid, elem),
        VectorAm::Ivfflat => ivfflat_insert_elem(ex, idx.oid, vi, rowid, elem),
    }
}

pub fn delete(ex: &mut Executor, idx: &IndexDesc, rowid: u64, _old_row: &[Datum]) -> Result<()> {
    let Some(vi) = info(ex, idx) else {
        return Ok(());
    };
    match vi.am {
        VectorAm::Hnsw => hnsw_delete_id(ex, idx.oid, vi, rowid),
        VectorAm::Ivfflat => ivfflat_delete_id(ex, idx.oid, rowid),
    }
}

pub fn update(
    ex: &mut Executor,
    idx: &IndexDesc,
    rowid: u64,
    old_row: &[Datum],
    new_row: &[Datum],
) -> Result<()> {
    let Some(vi) = info(ex, idx) else {
        return Ok(());
    };
    let old_v = extract_row_elem(ex, idx, vi.metric, old_row)?;
    let new_v = extract_row_elem(ex, idx, vi.metric, new_row)?;
    if old_v == new_v {
        return Ok(());
    }
    delete(ex, idx, rowid, old_row)?;
    insert(ex, idx, rowid, new_row)
}

pub fn build(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc) -> Result<u64> {
    let Some(vi) = info(ex, idx) else {
        return Ok(0);
    };
    validate_build_options(ex, idx, vi.am)?;
    invalidate_node_cache(idx.oid);
    let prefix = index_key::index_prefix(idx.oid);
    let upper = prefix_upper_bound(&prefix);
    let upper_b = upper.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
    let is_fresh = kv_scan_vec(&*ex.txn(), Bound::Included(prefix.as_slice()), upper_b, 1)?.is_empty();
    if !is_fresh {
        clear_prefix(ex, &prefix)?;
    }
    let mut cursor = HeapCursor::new(td.oid);
    let mut rows: Vec<(u64, Elem)> = Vec::new();
    let mut ticks = 0u32;
    while let Some((rowid, row)) = cursor.next(ex, td, None)? {
        ex.tick(&mut ticks)?;
        if let Some(elem) = extract_row_elem(ex, idx, vi.metric, &row)? {
            rows.push((rowid, elem));
        }
    }
    match vi.am {
        VectorAm::Hnsw => hnsw_build_from_rows(ex, idx.oid, vi, rows, is_fresh),
        VectorAm::Ivfflat => ivfflat_build_from_rows(ex, idx.oid, vi, &rows),
    }
}

/// Evaluate the query element directly from `order_by[0]` (`col <op> query_expr`), preserving
/// bit strings and high-dimensional `sparsevec` values without intermediate packing.
pub fn eval_query_elem(ex: &mut Executor, order_by: &[BoundExpr], metric: VectorMetric) -> Result<Option<Elem>> {
    let Some(first) = order_by.first() else {
        return Ok(None);
    };
    let ExprKind::Op(o) = &first.kind else {
        return Ok(None);
    };
    let Some(rhs) = o.args.get(1) else {
        return Ok(None);
    };
    let val = eval(ex, rhs, &[])?;
    match val {
        Datum::Null => Ok(None),
        Datum::Bits(bs) if metric.is_bit() => {
            let mut bytes = bs.bytes().to_vec();
            mask_trailing_bits(bs.len(), &mut bytes);
            Ok(Some(Elem::Bits { bit_len: bs.len(), bytes }))
        }
        Datum::Bits(bs) => {
            let packed = pack_bits_to_f32(bs.len(), bs.bytes())?;
            Ok(Some(elem_from_query_f32(metric, &packed)?))
        }
        Datum::Text(s) => Ok(Some(decode_text_elem(&s)?)),
        _ => Ok(None),
    }
}

/// Evaluate the query vector from `order_by[0]` (`col <op> query_expr`).
pub fn eval_query_vector(ex: &mut Executor, order_by: &[BoundExpr]) -> Result<Option<Vec<f32>>> {
    let Some(first) = order_by.first() else {
        return Ok(None);
    };
    let ExprKind::Op(o) = &first.kind else {
        return Ok(None);
    };
    let Some(rhs) = o.args.get(1) else {
        return Ok(None);
    };
    let val = eval(ex, rhs, &[])?;
    match val {
        Datum::Null => Ok(None),
        Datum::Bits(bs) => Ok(Some(pack_bits_to_f32(bs.len(), bs.bytes())?)),
        Datum::Text(s) => Ok(Some(decode_index_vector(&s)?)),
        _ => Ok(None),
    }
}

#[cfg(test)]
#[path = "vector_index_tests.rs"]
mod tests;


#[cfg(test)]
#[path = "vector_index_wave53_tests.rs"]
mod wave53_tests;
