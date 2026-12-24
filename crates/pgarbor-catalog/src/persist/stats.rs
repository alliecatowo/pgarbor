//! Reading statistics rows one by one, and their stamp (amendment `pgarbor-catalog-statistics-writes`).

use super::{codec, keys};
use crate::model::{CatalogObject, ObjKind, RelationStats};
use pgarbor_common::{KvRead, Oid, PgError, Result};
use std::sync::Arc;

pub use pgarbor_common::stats_keys::{is_stats_key, is_stats_row_key, stats_stamp_key};

/// The key of the statistics row of `relation`.
pub fn stats_key(relation: Oid) -> Vec<u8> {
    keys::object_key(ObjKind::Stats, relation)
}

/// The statistics of `relation` as `kv` shows them.
pub fn read_stats(kv: &dyn KvRead, relation: Oid) -> Result<Option<Arc<RelationStats>>> {
    let key = stats_key(relation);
    let Some(bytes) = kv.get(&key)? else { return Ok(None) };
    match codec::decode_object(ObjKind::Stats, &key, &bytes)? {
        CatalogObject::Stats(s) => Ok(Some(s)),
        _ => Err(PgError::internal("a statistics key holds another object")),
    }
}

/// The stamp of the statistics; 0 before the first change.
pub fn read_stats_stamp(kv: &dyn KvRead) -> Result<u64> {
    let Some(bytes) = kv.get(&stats_stamp_key())? else { return Ok(0) };
    let bytes: [u8; 8] = bytes.as_slice().try_into().map_err(|_| PgError::internal("malformed statistics stamp"))?;
    Ok(u64::from_be_bytes(bytes))
}
