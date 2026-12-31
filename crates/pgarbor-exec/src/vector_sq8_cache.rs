//! Bounded O(1) LRU cache for disk-backed HNSW node quantization payloads and adjacency lists.
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock, PoisonError};

use pgarbor_common::{BranchId, Oid};

use super::DEFAULT_NODE_CACHE_MB;

/// Scope identifying one immutable MVCC snapshot of a vector index across engines,
/// databases, branches, branch resets, B-tree roots, and distance metrics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DiskNodeCacheScope {
    pub engine_addr: usize, pub db_oid: Oid, pub branch: BranchId, pub branch_generation: u64,
    pub root: u64, pub idx_oid: Oid, pub metric: u8, pub snap_seq: u64,
}

impl DiskNodeCacheScope {
    /// Scope for a query-local (non-shared) cache keyed only by `(idx_oid, metric)`.
    #[inline]
    pub const fn local(idx_oid: Oid, metric: u8) -> Self {
        Self { engine_addr: 0, db_oid: 0, branch: BranchId([0u8; 16]), branch_generation: 0, root: 0, idx_oid, metric, snap_seq: 0 }
    }
}

/// Cache key scoping a disk-backed HNSW node payload to an exact engine, database, branch,
/// branch generation, B-tree root, index, metric, MVCC snapshot, and rowid.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DiskNodeCacheKey {
    pub engine_addr: usize, pub db_oid: Oid, pub branch: BranchId, pub branch_generation: u64,
    pub root: u64, pub idx_oid: Oid, pub metric: u8, pub snap_seq: u64, pub rowid: u64,
}

impl DiskNodeCacheKey {
    #[inline]
    pub const fn from_scope(s: DiskNodeCacheScope, rowid: u64) -> Self {
        Self {
            engine_addr: s.engine_addr, db_oid: s.db_oid, branch: s.branch, branch_generation: s.branch_generation,
            root: s.root, idx_oid: s.idx_oid, metric: s.metric, snap_seq: s.snap_seq, rowid,
        }
    }

    #[inline]
    pub const fn local(idx_oid: Oid, metric: u8, rowid: u64) -> Self {
        Self::from_scope(DiskNodeCacheScope::local(idx_oid, metric), rowid)
    }
}

/// Cached node payload for disk-backed HNSW beam search.
#[derive(Clone, Debug)]
pub struct CachedDiskNode {
    pub qbytes: Vec<u8>,
    pub neighbors: Vec<Vec<u64>>,
    neighbors_loaded: bool,
    pub(super) bytes: usize,
}

impl CachedDiskNode {
    pub fn new(qbytes: Vec<u8>, neighbors: Vec<Vec<u64>>) -> Self {
        let nb_bytes: usize = neighbors
            .iter()
            .map(|l| l.len().saturating_mul(std::mem::size_of::<u64>()))
            .sum();
        let bytes = qbytes.len().saturating_add(nb_bytes).saturating_add(64);
        Self { qbytes, neighbors, neighbors_loaded: true, bytes }
    }

    /// Construct a cache entry holding only quantized vector bytes (neighbors fetched lazily).
    pub fn from_qbytes(qbytes: Vec<u8>) -> Self {
        let bytes = qbytes.len().saturating_add(64);
        Self { qbytes, neighbors: Vec::new(), neighbors_loaded: false, bytes }
    }

    #[inline]
    pub fn layer_neighbors(&self, layer: usize) -> Option<&[u64]> {
        if !self.neighbors_loaded {
            return None;
        }
        self.neighbors.get(layer).map(Vec::as_slice)
    }

    #[inline]
    pub fn has_neighbors(&self) -> bool {
        self.neighbors_loaded
    }
}

#[derive(Debug)]
struct LruEntry {
    key: DiskNodeCacheKey,
    node: CachedDiskNode,
    prev: Option<usize>,
    next: Option<usize>,
}

/// Bounded O(1) LRU cache for disk-backed HNSW node quantization payloads and adjacency lists,
/// keyed by [`DiskNodeCacheKey`].
#[derive(Debug)]
pub struct DiskHnswNodeCache {
    max_bytes: usize,
    used_bytes: usize,
    evictions: u64,
    entries: HashMap<DiskNodeCacheKey, usize>,
    slots: Vec<Option<LruEntry>>,
    free: Vec<usize>,
    head: Option<usize>, // most recently used
    tail: Option<usize>, // least recently used
}

/// Return the bounded shared process-wide disk-backed HNSW node cache
/// (initialized to [`DEFAULT_NODE_CACHE_MB`] MiB; resizable via [`DiskHnswNodeCache::set_max_bytes`]).
pub fn global_disk_node_cache() -> &'static Mutex<DiskHnswNodeCache> {
    static CACHE: OnceLock<Mutex<DiskHnswNodeCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(DiskHnswNodeCache::with_mb(DEFAULT_NODE_CACHE_MB)))
}

/// Remove all entries for `idx_oid` from the shared process-wide node cache.
pub fn invalidate_global_node_cache(idx_oid: Oid) {
    let mut guard = global_disk_node_cache().lock().unwrap_or_else(PoisonError::into_inner);
    guard.invalidate_index(idx_oid);
}

impl DiskHnswNodeCache {
    pub fn with_max_bytes(max_bytes: usize) -> Self {
        Self { max_bytes, used_bytes: 0, evictions: 0, entries: HashMap::new(), slots: Vec::new(), free: Vec::new(), head: None, tail: None }
    }
    pub fn with_mb(node_cache_mb: usize) -> Self { Self::with_max_bytes(node_cache_mb.saturating_mul(1024 * 1024)) }
    #[inline] pub fn len(&self) -> usize { self.entries.len() }
    #[inline] pub fn is_empty(&self) -> bool { self.entries.is_empty() }
    #[inline] pub fn used_bytes(&self) -> usize { self.used_bytes }
    #[inline] pub fn max_bytes(&self) -> usize { self.max_bytes }
    #[inline] pub fn evictions(&self) -> u64 { self.evictions }

    /// Update the cache byte budget, evicting LRU entries immediately if `used_bytes > max_bytes`.
    pub fn set_max_bytes(&mut self, max_bytes: usize) {
        self.max_bytes = max_bytes;
        while self.used_bytes > self.max_bytes && self.evict_lru() {}
    }

    #[inline]
    fn default_key(idx_oid: Oid, rowid: u64) -> DiskNodeCacheKey { DiskNodeCacheKey::local(idx_oid, 0, rowid) }

    fn unlink(&mut self, idx: usize) {
        let Some((prev, next)) = self.slots[idx].as_ref().map(|e| (e.prev, e.next)) else { return };
        match prev {
            Some(p) => if let Some(pe) = self.slots[p].as_mut() { pe.next = next; },
            None => self.head = next,
        }
        match next {
            Some(n) => if let Some(ne) = self.slots[n].as_mut() { ne.prev = prev; },
            None => self.tail = prev,
        }
        if let Some(e) = self.slots[idx].as_mut() {
            (e.prev, e.next) = (None, None);
        }
    }

    fn push_front(&mut self, idx: usize) {
        let old_head = self.head;
        if let Some(e) = self.slots[idx].as_mut() {
            (e.prev, e.next) = (None, old_head);
        }
        match old_head {
            Some(h) => if let Some(he) = self.slots[h].as_mut() { he.prev = Some(idx); },
            None => self.tail = Some(idx),
        }
        self.head = Some(idx);
    }

    fn remove_slot(&mut self, idx: usize) {
        self.unlink(idx);
        if let Some(entry) = self.slots[idx].take() {
            self.used_bytes = self.used_bytes.saturating_sub(entry.node.bytes);
            self.free.push(idx);
        }
    }

    /// Look up a cached node by full snapshot key and promote it to MRU in O(1).
    pub fn get_keyed(&mut self, key: DiskNodeCacheKey) -> Option<&CachedDiskNode> {
        let idx = *self.entries.get(&key)?;
        self.unlink(idx);
        self.push_front(idx);
        self.slots[idx].as_ref().map(|e| &e.node)
    }

    /// Look up quantized bytes only (non-empty) and promote to MRU in O(1).
    pub fn get_qbytes(&mut self, key: DiskNodeCacheKey) -> Option<Vec<u8>> {
        let node = self.get_keyed(key)?;
        if node.qbytes.is_empty() { None } else { Some(node.qbytes.clone()) }
    }

    /// Look up layer-0 neighbors only when previously loaded, promoting to MRU in O(1).
    pub fn get_l0(&mut self, key: DiskNodeCacheKey) -> Option<Vec<u64>> {
        let node = self.get_keyed(key)?;
        node.layer_neighbors(0).map(|s| s.to_vec())
    }

    /// Look up a cached node in the unkeyed/local namespace and refresh its LRU position in O(1).
    pub fn get(&mut self, idx_oid: Oid, rowid: u64) -> Option<&CachedDiskNode> {
        self.get_keyed(Self::default_key(idx_oid, rowid))
    }

    /// Insert a node by full snapshot key, evicting LRU entries in O(1) until within `max_bytes`.
    /// Removes any existing entry for `key` even when the replacement exceeds `max_bytes`.
    pub fn insert_keyed(&mut self, key: DiskNodeCacheKey, node: CachedDiskNode) {
        if let Some(prev_idx) = self.entries.remove(&key) {
            self.remove_slot(prev_idx);
        }
        if self.max_bytes == 0 || node.bytes > self.max_bytes {
            return;
        }
        while self.used_bytes.saturating_add(node.bytes) > self.max_bytes {
            if !self.evict_lru() {
                break;
            }
        }
        self.used_bytes = self.used_bytes.saturating_add(node.bytes);
        let entry = LruEntry { key, node, prev: None, next: None };
        let idx = if let Some(slot_idx) = self.free.pop() {
            self.slots[slot_idx] = Some(entry);
            slot_idx
        } else {
            let slot_idx = self.slots.len();
            self.slots.push(Some(entry));
            slot_idx
        };
        self.entries.insert(key, idx);
        self.push_front(idx);
    }

    /// Cache quantized bytes for `key`, preserving any already-loaded neighbors.
    pub fn upsert_qbytes(&mut self, key: DiskNodeCacheKey, qbytes: Vec<u8>) {
        if let Some(&idx) = self.entries.get(&key)
            && let Some(existing) = self.slots[idx].as_ref()
            && existing.node.has_neighbors()
        {
            let neighbors = existing.node.neighbors.clone();
            self.insert_keyed(key, CachedDiskNode::new(qbytes, neighbors));
            return;
        }
        self.insert_keyed(key, CachedDiskNode::from_qbytes(qbytes));
    }

    /// Cache layer-0 neighbors for `key`, preserving any already-cached quantized bytes and upper layers.
    pub fn upsert_l0(&mut self, key: DiskNodeCacheKey, l0: Vec<u64>) {
        let (qbytes, mut neighbors) = self
            .entries
            .get(&key)
            .and_then(|&idx| self.slots[idx].as_ref())
            .map(|e| (e.node.qbytes.clone(), e.node.neighbors.clone()))
            .unwrap_or_default();
        if neighbors.is_empty() {
            neighbors.push(l0);
        } else {
            neighbors[0] = l0;
        }
        self.insert_keyed(key, CachedDiskNode::new(qbytes, neighbors));
    }

    /// Insert a node in the unkeyed/local namespace, evicting LRU entries until within `max_bytes`.
    pub fn insert(&mut self, idx_oid: Oid, rowid: u64, node: CachedDiskNode) {
        self.insert_keyed(Self::default_key(idx_oid, rowid), node);
    }

    fn invalidate_where(&mut self, pred: impl Fn(&DiskNodeCacheKey) -> bool) {
        let keys: Vec<DiskNodeCacheKey> = self.entries.keys().copied().filter(|k| pred(k)).collect();
        for k in keys {
            if let Some(idx) = self.entries.remove(&k) {
                self.remove_slot(idx);
            }
        }
    }

    /// Remove all cached entries belonging to `engine_addr` (guards against heap-address reuse).
    pub fn invalidate_engine(&mut self, engine_addr: usize) {
        self.invalidate_where(|k| k.engine_addr == engine_addr);
    }

    /// Remove all cached entries belonging to `idx_oid` across all branches and snapshots.
    pub fn invalidate_index(&mut self, idx_oid: Oid) {
        self.invalidate_where(|k| k.idx_oid == idx_oid);
    }

    /// Remove all cached entries belonging to `(branch, idx_oid)`.
    pub fn invalidate_branch_index(&mut self, branch: BranchId, idx_oid: Oid) {
        self.invalidate_where(|k| k.branch == branch && k.idx_oid == idx_oid);
    }

    fn evict_lru(&mut self) -> bool {
        let Some(idx) = self.tail else { return false };
        let Some(key) = self.slots[idx].as_ref().map(|e| e.key) else { return false };
        self.entries.remove(&key);
        self.remove_slot(idx);
        self.evictions = self.evictions.saturating_add(1);
        true
    }
}
