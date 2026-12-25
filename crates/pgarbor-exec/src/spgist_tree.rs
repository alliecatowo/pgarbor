//! Genuine SP-GiST space-partitioned tree traversal: quadtree (`quad_point_ops`) and radix prefix
//! trie (`text_ops`), persisted in KV under `[index_oid u32 BE][col u8][b'S']`.
//!
//! Unlike full-index scans, both trees partition space into non-overlapping regions so predicates
//! skip entire disjoint quadrants or mismatched byte-prefix subtrees in O(log N + k).

use std::cmp::Ordering;
use std::collections::BinaryHeap;

use pgarbor_common::{KvRead, KvWrite, Oid, PgError, Result};

const META_VERSION: u8 = 1;
const QUAD_BUCKET_CAP: usize = 16;
const RADIX_BUCKET_CAP: usize = 16;

/// Traversal counters proving SP-GiST subtree pruning.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SpGistStats {
    pub nodes_visited: u64,
    pub subtrees_pruned: u64,
    pub leaves_visited: u64,
    pub candidates: u64,
}

#[derive(Clone, Copy, Debug)]
struct TotalF64(f64);

impl PartialEq for TotalF64 {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for TotalF64 {}

impl PartialOrd for TotalF64 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TotalF64 {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0
            .partial_cmp(&other.0)
            .unwrap_or_else(|| self.0.is_nan().cmp(&other.0.is_nan()))
    }
}

fn quad_meta_key(index_oid: Oid, col: u8) -> [u8; 8] {
    let oid = index_oid.to_be_bytes();
    [oid[0], oid[1], oid[2], oid[3], col, b'S', b'Q', b'M']
}

fn quad_node_key(index_oid: Oid, col: u8, node_id: u64) -> [u8; 16] {
    let oid = index_oid.to_be_bytes();
    let nid = node_id.to_be_bytes();
    [
        oid[0], oid[1], oid[2], oid[3], col, b'S', b'Q', b'N',
        nid[0], nid[1], nid[2], nid[3], nid[4], nid[5], nid[6], nid[7],
    ]
}

fn radix_meta_key(index_oid: Oid, col: u8) -> [u8; 8] {
    let oid = index_oid.to_be_bytes();
    [oid[0], oid[1], oid[2], oid[3], col, b'S', b'R', b'M']
}

fn radix_node_key(index_oid: Oid, col: u8, node_id: u64) -> [u8; 16] {
    let oid = index_oid.to_be_bytes();
    let nid = node_id.to_be_bytes();
    [
        oid[0], oid[1], oid[2], oid[3], col, b'S', b'R', b'N',
        nid[0], nid[1], nid[2], nid[3], nid[4], nid[5], nid[6], nid[7],
    ]
}

fn encode_meta(root: u64, next_id: u64, count: u64) -> [u8; 25] {
    let mut out = [0u8; 25];
    out[0] = META_VERSION;
    out[1..9].copy_from_slice(&root.to_le_bytes());
    out[9..17].copy_from_slice(&next_id.to_le_bytes());
    out[17..25].copy_from_slice(&count.to_le_bytes());
    out
}

fn decode_meta(bytes: &[u8]) -> Result<(u64, u64, u64)> {
    let corrupt = || PgError::corruption("invalid SP-GiST metadata");
    if bytes.len() != 25 || bytes[0] != META_VERSION {
        return Err(corrupt());
    }
    let u64_at = |o: usize| -> Result<u64> {
        let s: [u8; 8] = bytes.get(o..o + 8).and_then(|b| b.try_into().ok()).ok_or_else(corrupt)?;
        Ok(u64::from_le_bytes(s))
    };
    Ok((u64_at(1)?, u64_at(9)?, u64_at(17)?))
}

// -----------------------------------------------------------------------------
// Quadtree (`quad_point_ops`)
// -----------------------------------------------------------------------------

/// Axis-aligned box used for SP-GiST quadtree range queries.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct QuadBox {
    pub min_x: f64,
    pub min_y: f64,
    pub max_x: f64,
    pub max_y: f64,
}

impl QuadBox {
    pub fn contains_point(self, x: f64, y: f64) -> bool {
        !x.is_nan()
            && !y.is_nan()
            && x >= self.min_x
            && x <= self.max_x
            && y >= self.min_y
            && y <= self.max_y
    }

    pub fn min_distance_sq(self, qx: f64, qy: f64) -> f64 {
        let dx = if qx < self.min_x {
            self.min_x - qx
        } else if qx > self.max_x {
            qx - self.max_x
        } else {
            0.0
        };
        let dy = if qy < self.min_y {
            self.min_y - qy
        } else if qy > self.max_y {
            qy - self.max_y
        } else {
            0.0
        };
        dx * dx + dy * dy
    }
}

/// Quadrant numbering matching PG `spgquadtreeproc.c`: 0=NE, 1=NW, 2=SW, 3=SE.
fn quadrant(px: f64, py: f64, x: f64, y: f64) -> usize {
    match (TotalF64(x) >= TotalF64(px), TotalF64(y) >= TotalF64(py)) {
        (true, true) => 0,
        (false, true) => 1,
        (false, false) => 2,
        (true, false) => 3,
    }
}

#[derive(Clone, Debug)]
enum QuadNode {
    Leaf(Vec<(f64, f64, u64)>),
    Inner { px: f64, py: f64, children: [u64; 4] },
}

impl QuadNode {
    fn encode(&self) -> Vec<u8> {
        match self {
            QuadNode::Leaf(pts) => {
                let mut out = Vec::with_capacity(6 + pts.len() * 24);
                out.push(META_VERSION);
                out.push(0);
                out.extend_from_slice(&(pts.len() as u32).to_le_bytes());
                for &(x, y, rowid) in pts {
                    out.extend_from_slice(&x.to_le_bytes());
                    out.extend_from_slice(&y.to_le_bytes());
                    out.extend_from_slice(&rowid.to_le_bytes());
                }
                out
            }
            QuadNode::Inner { px, py, children } => {
                let mut out = Vec::with_capacity(50);
                out.push(META_VERSION);
                out.push(1);
                out.extend_from_slice(&px.to_le_bytes());
                out.extend_from_slice(&py.to_le_bytes());
                for &c in children {
                    out.extend_from_slice(&c.to_le_bytes());
                }
                out
            }
        }
    }

    fn decode(bytes: &[u8]) -> Result<QuadNode> {
        let corrupt = || PgError::corruption("invalid SP-GiST quadtree node");
        if bytes.len() < 2 || bytes[0] != META_VERSION {
            return Err(corrupt());
        }
        let f64_at = |o: usize| -> Result<f64> {
            let s: [u8; 8] = bytes.get(o..o + 8).and_then(|b| b.try_into().ok()).ok_or_else(corrupt)?;
            Ok(f64::from_le_bytes(s))
        };
        let u64_at = |o: usize| -> Result<u64> {
            let s: [u8; 8] = bytes.get(o..o + 8).and_then(|b| b.try_into().ok()).ok_or_else(corrupt)?;
            Ok(u64::from_le_bytes(s))
        };
        match bytes[1] {
            0 => {
                if bytes.len() < 6 {
                    return Err(corrupt());
                }
                let count = u32::from_le_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]) as usize;
                let expected = 6usize.checked_add(count.checked_mul(24).ok_or_else(corrupt)?).ok_or_else(corrupt)?;
                if bytes.len() != expected {
                    return Err(corrupt());
                }
                let mut pts = Vec::with_capacity(count);
                let mut off = 6;
                for _ in 0..count {
                    pts.push((f64_at(off)?, f64_at(off + 8)?, u64_at(off + 16)?));
                    off += 24;
                }
                Ok(QuadNode::Leaf(pts))
            }
            1 => {
                if bytes.len() != 50 {
                    return Err(corrupt());
                }
                let px = f64_at(2)?;
                let py = f64_at(10)?;
                let children = [u64_at(18)?, u64_at(26)?, u64_at(34)?, u64_at(42)?];
                Ok(QuadNode::Inner { px, py, children })
            }
            _ => Err(corrupt()),
        }
    }
}

/// Bulk-build an SP-GiST quadtree from `(x, y, rowid)` points using median pivots for balance.
pub fn quad_bulk_build(
    kv: &mut dyn KvWrite,
    index_oid: Oid,
    col: u8,
    points: &[(f64, f64, u64)],
) -> Result<()> {
    if points.is_empty() {
        return kv.put(&quad_meta_key(index_oid, col), &encode_meta(0, 1, 0));
    }
    let mut next_id = 1u64;
    let root = quad_build_rec(kv, index_oid, col, points.to_vec(), &mut next_id, 0)?;
    kv.put(&quad_meta_key(index_oid, col), &encode_meta(root, next_id, points.len() as u64))
}

fn quad_build_rec(
    kv: &mut dyn KvWrite,
    index_oid: Oid,
    col: u8,
    pts: Vec<(f64, f64, u64)>,
    next_id: &mut u64,
    depth: usize,
) -> Result<u64> {
    let id = *next_id;
    *next_id += 1;
    if pts.len() <= QUAD_BUCKET_CAP || depth >= 32 {
        kv.put(&quad_node_key(index_oid, col, id), &QuadNode::Leaf(pts).encode())?;
        return Ok(id);
    }
    let mut xs: Vec<TotalF64> = pts.iter().map(|p| TotalF64(p.0)).collect();
    let mut ys: Vec<TotalF64> = pts.iter().map(|p| TotalF64(p.1)).collect();
    xs.sort_unstable();
    ys.sort_unstable();
    let px = xs[xs.len() / 2].0;
    let py = ys[ys.len() / 2].0;
    let mut buckets: [Vec<(f64, f64, u64)>; 4] = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
    for p in pts {
        buckets[quadrant(px, py, p.0, p.1)].push(p);
    }
    // Avoid infinite recursion when all points coincide.
    if buckets.iter().filter(|b| !b.is_empty()).count() <= 1 {
        let all = buckets.into_iter().find(|b| !b.is_empty()).unwrap_or_default();
        kv.put(&quad_node_key(index_oid, col, id), &QuadNode::Leaf(all).encode())?;
        return Ok(id);
    }
    let mut children = [0u64; 4];
    for (q, b) in buckets.into_iter().enumerate() {
        if !b.is_empty() {
            children[q] = quad_build_rec(kv, index_oid, col, b, next_id, depth + 1)?;
        }
    }
    kv.put(&quad_node_key(index_oid, col, id), &QuadNode::Inner { px, py, children }.encode())?;
    Ok(id)
}

/// Pruned SP-GiST quadtree box search (`point <@ box`). Visits ONLY intersecting quadrants.
pub fn quad_search_box(
    kv: &dyn KvRead,
    index_oid: Oid,
    col: u8,
    query: QuadBox,
) -> Result<(Vec<u64>, SpGistStats)> {
    let mut stats = SpGistStats::default();
    let Some(bytes) = kv.get(&quad_meta_key(index_oid, col))? else {
        return Ok((Vec::new(), stats));
    };
    let (root, _, _) = decode_meta(&bytes)?;
    if root == 0 {
        return Ok((Vec::new(), stats));
    }
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(node_id) = stack.pop() {
        let raw = kv
            .get(&quad_node_key(index_oid, col, node_id))?
            .ok_or_else(|| PgError::corruption(format!("missing quadtree node {node_id}")))?;
        match QuadNode::decode(&raw)? {
            QuadNode::Leaf(pts) => {
                stats.leaves_visited += 1;
                for (x, y, rowid) in pts {
                    if query.contains_point(x, y) {
                        out.push(rowid);
                    }
                }
            }
            QuadNode::Inner { px, py, children } => {
                stats.nodes_visited += 1;
                let ne = query.max_x >= px && query.max_y >= py;
                let nw = query.min_x < px && query.max_y >= py;
                let sw = query.min_x < px && query.min_y < py;
                let se = query.max_x >= px && query.min_y < py;
                for (q, hit) in [(0, ne), (1, nw), (2, sw), (3, se)] {
                    if children[q] == 0 {
                        continue;
                    }
                    if hit {
                        stack.push(children[q]);
                    } else {
                        stats.subtrees_pruned += 1;
                    }
                }
            }
        }
    }
    stats.candidates = out.len() as u64;
    Ok((out, stats))
}

#[derive(Clone, Copy, Debug)]
struct QuadKnnItem {
    dist_sq: TotalF64,
    is_point: bool,
    ptr: u64,
}

impl PartialEq for QuadKnnItem {
    fn eq(&self, other: &Self) -> bool {
        self.dist_sq == other.dist_sq && self.is_point == other.is_point && self.ptr == other.ptr
    }
}

impl Eq for QuadKnnItem {}

impl PartialOrd for QuadKnnItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for QuadKnnItem {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .dist_sq
            .cmp(&self.dist_sq)
            .then_with(|| self.is_point.cmp(&other.is_point))
            .then_with(|| other.ptr.cmp(&self.ptr))
    }
}

/// Best-first branch-and-bound k-nearest-neighbor search on the SP-GiST quadtree.
pub fn quad_search_knn(
    kv: &dyn KvRead,
    index_oid: Oid,
    col: u8,
    qx: f64,
    qy: f64,
    limit: usize,
) -> Result<(Vec<(u64, f64)>, SpGistStats)> {
    let mut stats = SpGistStats::default();
    if limit == 0 {
        return Ok((Vec::new(), stats));
    }
    let Some(bytes) = kv.get(&quad_meta_key(index_oid, col))? else {
        return Ok((Vec::new(), stats));
    };
    let (root, _, _) = decode_meta(&bytes)?;
    if root == 0 {
        return Ok((Vec::new(), stats));
    }
    let mut heap = BinaryHeap::new();
    let mut bounds_stack = std::collections::HashMap::new();
    let whole = QuadBox {
        min_x: f64::NEG_INFINITY,
        min_y: f64::NEG_INFINITY,
        max_x: f64::INFINITY,
        max_y: f64::INFINITY,
    };
    bounds_stack.insert(root, whole);
    heap.push(QuadKnnItem { dist_sq: TotalF64(0.0), is_point: false, ptr: root });
    let mut out = Vec::with_capacity(limit.min(64));
    while let Some(item) = heap.pop() {
        if item.is_point {
            out.push((item.ptr, item.dist_sq.0.sqrt()));
            if out.len() >= limit {
                break;
            }
            continue;
        }
        let region = bounds_stack.remove(&item.ptr).unwrap_or(whole);
        let raw = kv
            .get(&quad_node_key(index_oid, col, item.ptr))?
            .ok_or_else(|| PgError::corruption(format!("missing quadtree node {}", item.ptr)))?;
        match QuadNode::decode(&raw)? {
            QuadNode::Leaf(pts) => {
                stats.leaves_visited += 1;
                for (x, y, rowid) in pts {
                    let dx = x - qx;
                    let dy = y - qy;
                    heap.push(QuadKnnItem { dist_sq: TotalF64(dx * dx + dy * dy), is_point: true, ptr: rowid });
                }
            }
            QuadNode::Inner { px, py, children } => {
                stats.nodes_visited += 1;
                let regions = [
                    QuadBox { min_x: px, min_y: py, max_x: region.max_x, max_y: region.max_y },
                    QuadBox { min_x: region.min_x, min_y: py, max_x: px, max_y: region.max_y },
                    QuadBox { min_x: region.min_x, min_y: region.min_y, max_x: px, max_y: py },
                    QuadBox { min_x: px, min_y: region.min_y, max_x: region.max_x, max_y: py },
                ];
                for q in 0..4 {
                    if children[q] != 0 {
                        bounds_stack.insert(children[q], regions[q]);
                        heap.push(QuadKnnItem {
                            dist_sq: TotalF64(regions[q].min_distance_sq(qx, qy)),
                            is_point: false,
                            ptr: children[q],
                        });
                    }
                }
            }
        }
    }
    stats.candidates = out.len() as u64;
    Ok((out, stats))
}

// -----------------------------------------------------------------------------
// Radix prefix trie (`text_ops`)
// -----------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum RadixNode {
    Leaf { entries: Vec<(Vec<u8>, u64)> },
    Inner { prefix: Vec<u8>, exact: Vec<u64>, edges: Vec<(u8, u64)> },
}

impl RadixNode {
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.push(META_VERSION);
        match self {
            RadixNode::Leaf { entries } => {
                out.push(0);
                out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
                for (k, rowid) in entries {
                    out.extend_from_slice(&(k.len() as u32).to_le_bytes());
                    out.extend_from_slice(k);
                    out.extend_from_slice(&rowid.to_le_bytes());
                }
            }
            RadixNode::Inner { prefix, exact, edges } => {
                out.push(1);
                out.extend_from_slice(&(prefix.len() as u32).to_le_bytes());
                out.extend_from_slice(prefix);
                out.extend_from_slice(&(exact.len() as u32).to_le_bytes());
                for &r in exact {
                    out.extend_from_slice(&r.to_le_bytes());
                }
                out.extend_from_slice(&(edges.len() as u32).to_le_bytes());
                for &(b, c) in edges {
                    out.push(b);
                    out.extend_from_slice(&c.to_le_bytes());
                }
            }
        }
        out
    }

    fn decode(bytes: &[u8]) -> Result<RadixNode> {
        let corrupt = || PgError::corruption("invalid SP-GiST radix node");
        if bytes.len() < 6 || bytes[0] != META_VERSION {
            return Err(corrupt());
        }
        let u32_at = |o: usize| -> Result<u32> {
            let s: [u8; 4] = bytes.get(o..o + 4).and_then(|b| b.try_into().ok()).ok_or_else(corrupt)?;
            Ok(u32::from_le_bytes(s))
        };
        let u64_at = |o: usize| -> Result<u64> {
            let s: [u8; 8] = bytes.get(o..o + 8).and_then(|b| b.try_into().ok()).ok_or_else(corrupt)?;
            Ok(u64::from_le_bytes(s))
        };
        match bytes[1] {
            0 => {
                let count = u32_at(2)? as usize;
                let mut off = 6;
                let mut entries = Vec::with_capacity(count);
                for _ in 0..count {
                    let len = u32_at(off)? as usize;
                    off += 4;
                    let key = bytes.get(off..off + len).ok_or_else(corrupt)?.to_vec();
                    off += len;
                    let rowid = u64_at(off)?;
                    off += 8;
                    entries.push((key, rowid));
                }
                if off != bytes.len() {
                    return Err(corrupt());
                }
                Ok(RadixNode::Leaf { entries })
            }
            1 => {
                let plen = u32_at(2)? as usize;
                let mut off = 6;
                let prefix = bytes.get(off..off + plen).ok_or_else(corrupt)?.to_vec();
                off += plen;
                let elen = u32_at(off)? as usize;
                off += 4;
                let mut exact = Vec::with_capacity(elen);
                for _ in 0..elen {
                    exact.push(u64_at(off)?);
                    off += 8;
                }
                let n_edges = u32_at(off)? as usize;
                off += 4;
                let mut edges = Vec::with_capacity(n_edges);
                for _ in 0..n_edges {
                    let b = *bytes.get(off).ok_or_else(corrupt)?;
                    let c = u64_at(off + 1)?;
                    off += 9;
                    edges.push((b, c));
                }
                if off != bytes.len() {
                    return Err(corrupt());
                }
                Ok(RadixNode::Inner { prefix, exact, edges })
            }
            _ => Err(corrupt()),
        }
    }
}

fn common_prefix_len(entries: &[(Vec<u8>, u64)]) -> usize {
    let Some(first) = entries.first() else { return 0 };
    let mut len = first.0.len();
    for (k, _) in &entries[1..] {
        len = len.min(k.len());
        let mut i = 0;
        while i < len && k[i] == first.0[i] {
            i += 1;
        }
        len = i;
        if len == 0 {
            break;
        }
    }
    len
}

/// Bulk-build a compressed SP-GiST radix prefix trie from `(bytes, rowid)` entries.
pub fn radix_bulk_build(
    kv: &mut dyn KvWrite,
    index_oid: Oid,
    col: u8,
    entries: &[(Vec<u8>, u64)],
) -> Result<()> {
    if entries.is_empty() {
        return kv.put(&radix_meta_key(index_oid, col), &encode_meta(0, 1, 0));
    }
    let mut next_id = 1u64;
    let root = radix_build_rec(kv, index_oid, col, entries.to_vec(), &mut next_id, 0)?;
    kv.put(&radix_meta_key(index_oid, col), &encode_meta(root, next_id, entries.len() as u64))
}

fn radix_build_rec(
    kv: &mut dyn KvWrite,
    index_oid: Oid,
    col: u8,
    mut entries: Vec<(Vec<u8>, u64)>,
    next_id: &mut u64,
    depth: usize,
) -> Result<u64> {
    let id = *next_id;
    *next_id += 1;
    if entries.len() <= RADIX_BUCKET_CAP || depth >= 64 {
        kv.put(&radix_node_key(index_oid, col, id), &RadixNode::Leaf { entries }.encode())?;
        return Ok(id);
    }
    let lcp = common_prefix_len(&entries);
    let prefix = entries[0].0[..lcp].to_vec();
    let mut exact = Vec::new();
    let mut groups: std::collections::BTreeMap<u8, Vec<(Vec<u8>, u64)>> = std::collections::BTreeMap::new();
    for (k, r) in entries.drain(..) {
        if k.len() == lcp {
            exact.push(r);
        } else {
            let label = k[lcp];
            let suffix = k[lcp + 1..].to_vec();
            groups.entry(label).or_default().push((suffix, r));
        }
    }
    let mut edges = Vec::with_capacity(groups.len());
    for (label, sub) in groups {
        let child = radix_build_rec(kv, index_oid, col, sub, next_id, depth + 1)?;
        edges.push((label, child));
    }
    kv.put(&radix_node_key(index_oid, col, id), &RadixNode::Inner { prefix, exact, edges }.encode())?;
    Ok(id)
}

/// Pruned SP-GiST radix prefix search (`^@` / `LIKE 'prefix%'`).
pub fn radix_search_prefix(
    kv: &dyn KvRead,
    index_oid: Oid,
    col: u8,
    prefix: &[u8],
) -> Result<(Vec<u64>, SpGistStats)> {
    let mut stats = SpGistStats::default();
    let Some(bytes) = kv.get(&radix_meta_key(index_oid, col))? else {
        return Ok((Vec::new(), stats));
    };
    let (root, _, _) = decode_meta(&bytes)?;
    if root == 0 {
        return Ok((Vec::new(), stats));
    }
    let mut out = Vec::new();
    radix_prefix_rec(kv, index_oid, col, root, prefix, &mut out, &mut stats)?;
    stats.candidates = out.len() as u64;
    Ok((out, stats))
}

fn radix_prefix_rec(
    kv: &dyn KvRead,
    index_oid: Oid,
    col: u8,
    node_id: u64,
    rem: &[u8],
    out: &mut Vec<u64>,
    stats: &mut SpGistStats,
) -> Result<()> {
    let raw = kv
        .get(&radix_node_key(index_oid, col, node_id))?
        .ok_or_else(|| PgError::corruption(format!("missing radix node {node_id}")))?;
    match RadixNode::decode(&raw)? {
        RadixNode::Leaf { entries } => {
            stats.leaves_visited += 1;
            for (k, r) in entries {
                if k.starts_with(rem) {
                    out.push(r);
                }
            }
        }
        RadixNode::Inner { prefix, exact, edges } => {
            stats.nodes_visited += 1;
            let shared = prefix.len().min(rem.len());
            if prefix[..shared] != rem[..shared] {
                stats.subtrees_pruned += 1;
                return Ok(());
            }
            if rem.len() <= prefix.len() {
                // Entire subtree shares `rem`; collect all descendants without re-testing bytes.
                out.extend(exact);
                for (_, child) in edges {
                    radix_collect_all(kv, index_oid, col, child, out, stats)?;
                }
            } else {
                let next_byte = rem[prefix.len()];
                let next_rem = &rem[prefix.len() + 1..];
                for (label, child) in edges {
                    if label == next_byte {
                        radix_prefix_rec(kv, index_oid, col, child, next_rem, out, stats)?;
                    } else {
                        stats.subtrees_pruned += 1;
                    }
                }
            }
        }
    }
    Ok(())
}

fn radix_collect_all(
    kv: &dyn KvRead,
    index_oid: Oid,
    col: u8,
    node_id: u64,
    out: &mut Vec<u64>,
    stats: &mut SpGistStats,
) -> Result<()> {
    let raw = kv
        .get(&radix_node_key(index_oid, col, node_id))?
        .ok_or_else(|| PgError::corruption(format!("missing radix node {node_id}")))?;
    match RadixNode::decode(&raw)? {
        RadixNode::Leaf { entries } => {
            stats.leaves_visited += 1;
            out.extend(entries.into_iter().map(|(_, r)| r));
        }
        RadixNode::Inner { exact, edges, .. } => {
            stats.nodes_visited += 1;
            out.extend(exact);
            for (_, child) in edges {
                radix_collect_all(kv, index_oid, col, child, out, stats)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memtxn::MemTxn;

    #[test]
    fn quadtree_prunes_disjoint_quadrants_and_finds_nearest() {
        let mut kv = MemTxn::new();
        let pts: Vec<(f64, f64, u64)> = (0..50u64)
            .flat_map(|x| (0..50u64).map(move |y| (x as f64, y as f64, x * 50 + y + 1)))
            .collect();
        quad_bulk_build(&mut kv, 30001, 0, &pts).unwrap();

        let query = QuadBox { min_x: 5.0, min_y: 5.0, max_x: 7.0, max_y: 7.0 };
        let (found, stats) = quad_search_box(&kv, 30001, 0, query).unwrap();
        assert_eq!(found.len(), 9);
        assert!(stats.subtrees_pruned > 0, "expected quadrant pruning: {stats:?}");

        let (knn, kstats) = quad_search_knn(&kv, 30001, 0, 40.0, 40.0, 1).unwrap();
        assert_eq!(knn, vec![(40 * 50 + 40 + 1, 0.0)]);
        assert!(kstats.leaves_visited < 10);
    }

    #[test]
    fn radix_trie_prunes_unmatched_edges() {
        let mut kv = MemTxn::new();
        let mut rows = Vec::new();
        for p in ["alpha", "bravo", "charlie", "delta", "echo"] {
            for i in 0..100u64 {
                rows.push((format!("{p}/{i:04}").into_bytes(), rows.len() as u64 + 1));
            }
        }
        radix_bulk_build(&mut kv, 30002, 0, &rows).unwrap();
        let (found, stats) = radix_search_prefix(&kv, 30002, 0, b"charlie/004").unwrap();
        assert_eq!(found.len(), 10);
        assert!(stats.subtrees_pruned >= 4, "expected edge pruning: {stats:?}");
        assert!(stats.leaves_visited <= 2, "expected tiny leaf visit count: {stats:?}");
    }
}
