//! Genuine R-tree / GiST bounding-box tree index with pruned traversal and best-first KNN.
//!
//! Replaces full-index scans for geometric GiST indexes (`box_ops`, `point_ops`, `poly_ops`,
//! `circle_ops`) with a persistent KV-backed balanced 2D R-tree:
//! - Tree metadata key: `[index_oid u32 BE][col u8][b'G'][b'M']` -> `root u64 | next_id u64 | count u64`
//! - Node key:          `[index_oid u32 BE][col u8][b'G'][b'N'][node_id u64 BE]`
//!
//! Supports:
//! - STR (Sort-Tile-Recursive) bottom-up bulk packing for tight MBRs.
//! - Dynamic `insert` (minimum area-enlargement subtree selection + quadratic node split).
//! - Dynamic `delete` (pruned descent + MBR tightening).
//! - Depth-first pruned range/predicate traversal returning exact [`GistStats`].
//! - Best-first branch-and-bound k-nearest-neighbor (`<->`) traversal via a NaN-safe min-heap.

use std::cmp::Ordering;
use std::collections::BinaryHeap;

use pgarbor_common::{KvRead, KvWrite, Oid, PgError, Result};
use pgarbor_types::geometry::{bounding_box, Geo};

/// Default branching factor per R-tree node (fits comfortably inside one 8 KiB B+tree leaf).
pub const MAX_ENTRIES: usize = 32;
pub const MIN_ENTRIES: usize = MAX_ENTRIES / 4;

const NODE_LEAF: u8 = 0;
const NODE_INTERNAL: u8 = 1;
const META_VERSION: u8 = 1;

/// PG-compatible total ordering over `f64` (NaN equals itself and sorts above everything).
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

fn fmin(a: f64, b: f64) -> f64 {
    if TotalF64(b) < TotalF64(a) { b } else { a }
}

fn fmax(a: f64, b: f64) -> f64 {
    if TotalF64(b) > TotalF64(a) { b } else { a }
}

/// Axis-aligned 2D minimum bounding rectangle (MBR).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bounds2D {
    pub min_x: f64,
    pub min_y: f64,
    pub max_x: f64,
    pub max_y: f64,
}

impl Bounds2D {
    pub fn point(x: f64, y: f64) -> Bounds2D {
        Bounds2D { min_x: x, min_y: y, max_x: x, max_y: y }
    }

    pub fn from_geo(geo: &Geo) -> Option<Bounds2D> {
        let from_box = |b: pgarbor_types::geometry::GeoBox| Bounds2D {
            min_x: b.low.x,
            min_y: b.low.y,
            max_x: b.high.x,
            max_y: b.high.y,
        };
        match geo {
            Geo::Point(p) => Some(Bounds2D::point(p.x, p.y)),
            Geo::Lseg(pts) => Some(from_box(bounding_box(pts))),
            Geo::Box(b) => Some(from_box(*b)),
            Geo::Path { points, .. } | Geo::Polygon(points) => {
                (!points.is_empty()).then(|| from_box(bounding_box(points)))
            }
            Geo::Circle { center, radius } => Some(Bounds2D {
                min_x: center.x - radius,
                min_y: center.y - radius,
                max_x: center.x + radius,
                max_y: center.y + radius,
            }),
            Geo::Line { .. } => None,
        }
    }

    pub fn has_nan(self) -> bool {
        self.min_x.is_nan() || self.min_y.is_nan() || self.max_x.is_nan() || self.max_y.is_nan()
    }

    pub fn union(self, other: Bounds2D) -> Bounds2D {
        Bounds2D {
            min_x: fmin(self.min_x, other.min_x),
            min_y: fmin(self.min_y, other.min_y),
            max_x: fmax(self.max_x, other.max_x),
            max_y: fmax(self.max_y, other.max_y),
        }
    }

    pub fn area(self) -> f64 {
        let w = (self.max_x - self.min_x).max(0.0);
        let h = (self.max_y - self.min_y).max(0.0);
        if w.is_nan() || h.is_nan() { f64::INFINITY } else { w * h }
    }

    pub fn enlargement(self, other: Bounds2D) -> f64 {
        let u = self.union(other).area();
        let a = self.area();
        let d = u - a;
        if d.is_nan() { f64::INFINITY } else { d }
    }

    pub fn intersects(self, other: Bounds2D) -> bool {
        if self.has_nan() || other.has_nan() {
            return false;
        }
        self.min_x <= other.max_x
            && self.max_x >= other.min_x
            && self.min_y <= other.max_y
            && self.max_y >= other.min_y
    }

    pub fn contains(self, other: Bounds2D) -> bool {
        if self.has_nan() || other.has_nan() {
            return false;
        }
        self.min_x <= other.min_x
            && self.max_x >= other.max_x
            && self.min_y <= other.min_y
            && self.max_y >= other.max_y
    }

    pub fn center(self) -> (f64, f64) {
        ((self.min_x + self.max_x) * 0.5, (self.min_y + self.max_y) * 0.5)
    }

    /// Squared Euclidean minimum distance from point `(qx, qy)` to this MBR (`0.0` if inside).
    pub fn min_distance_sq(self, qx: f64, qy: f64) -> f64 {
        if self.has_nan() || qx.is_nan() || qy.is_nan() {
            return f64::INFINITY;
        }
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

/// Box query predicate mapped from PG GiST `box_ops` / `point_ops` strategies.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BoxPredicate {
    /// `&&` (overlaps): strategy 3.
    Overlaps(Bounds2D),
    /// `@>` (contains): strategy 7.
    Contains(Bounds2D),
    /// `<@` (contained by): strategy 8.
    ContainedBy(Bounds2D),
    /// `~=` (same): strategy 6.
    Same(Bounds2D),
    /// `<<` (strictly left): strategy 1.
    Left(Bounds2D),
    /// `>>` (strictly right): strategy 5.
    Right(Bounds2D),
    /// `<<|` (strictly below): strategy 10.
    Below(Bounds2D),
    /// `|>>` (strictly above): strategy 11.
    Above(Bounds2D),
}

impl BoxPredicate {
    pub fn from_strategy(strategy: i16, q: Bounds2D) -> Option<BoxPredicate> {
        match strategy {
            1 => Some(BoxPredicate::Left(q)),
            3 => Some(BoxPredicate::Overlaps(q)),
            5 => Some(BoxPredicate::Right(q)),
            6 => Some(BoxPredicate::Same(q)),
            7 => Some(BoxPredicate::Contains(q)),
            8 => Some(BoxPredicate::ContainedBy(q)),
            10 => Some(BoxPredicate::Below(q)),
            11 => Some(BoxPredicate::Above(q)),
            _ => None,
        }
    }

    /// Consistent check for an internal MBR: returns `false` only when NO descendant can match.
    pub fn internal_consistent(self, mbr: Bounds2D) -> bool {
        if mbr.has_nan() {
            return false;
        }
        match self {
            BoxPredicate::Overlaps(q) => mbr.intersects(q),
            BoxPredicate::Contains(q) | BoxPredicate::Same(q) => mbr.contains(q),
            BoxPredicate::ContainedBy(q) => mbr.intersects(q),
            BoxPredicate::Left(q) => mbr.min_x < q.min_x,
            BoxPredicate::Right(q) => mbr.max_x > q.max_x,
            BoxPredicate::Below(q) => mbr.min_y < q.min_y,
            BoxPredicate::Above(q) => mbr.max_y > q.max_y,
        }
    }

    /// Consistent check for a leaf entry MBR.
    pub fn leaf_consistent(self, box_: Bounds2D) -> bool {
        if box_.has_nan() {
            return false;
        }
        match self {
            BoxPredicate::Overlaps(q) => box_.intersects(q),
            BoxPredicate::Contains(q) => box_.contains(q),
            BoxPredicate::ContainedBy(q) => q.contains(box_),
            BoxPredicate::Same(q) => box_ == q,
            BoxPredicate::Left(q) => box_.max_x < q.min_x,
            BoxPredicate::Right(q) => box_.min_x > q.max_x,
            BoxPredicate::Below(q) => box_.max_y < q.min_y,
            BoxPredicate::Above(q) => box_.min_y > q.max_y,
        }
    }
}

/// Traversal counters proving pruned tree scans instead of full-index scans.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GistStats {
    pub internal_visited: u64,
    pub internal_pruned: u64,
    pub leaves_visited: u64,
    pub candidates: u64,
}

#[derive(Clone, Copy, Debug)]
struct GistEntry {
    bounds: Bounds2D,
    /// Leaf: heap `rowid`; Internal: child `node_id`.
    ptr: u64,
}

#[derive(Clone, Debug)]
struct GistNode {
    is_leaf: bool,
    entries: Vec<GistEntry>,
}

impl GistNode {
    fn mbr(&self) -> Option<Bounds2D> {
        self.entries.iter().map(|e| e.bounds).reduce(Bounds2D::union)
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(6 + self.entries.len() * 40);
        out.push(META_VERSION);
        out.push(if self.is_leaf { NODE_LEAF } else { NODE_INTERNAL });
        out.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        for e in &self.entries {
            out.extend_from_slice(&e.bounds.min_x.to_le_bytes());
            out.extend_from_slice(&e.bounds.min_y.to_le_bytes());
            out.extend_from_slice(&e.bounds.max_x.to_le_bytes());
            out.extend_from_slice(&e.bounds.max_y.to_le_bytes());
            out.extend_from_slice(&e.ptr.to_le_bytes());
        }
        out
    }

    fn decode(bytes: &[u8]) -> Result<GistNode> {
        let corrupt = || PgError::corruption("invalid GiST tree node");
        if bytes.len() < 6 || bytes[0] != META_VERSION {
            return Err(corrupt());
        }
        let is_leaf = match bytes[1] {
            NODE_LEAF => true,
            NODE_INTERNAL => false,
            _ => return Err(corrupt()),
        };
        let count = u32::from_le_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]) as usize;
        let expected = 6usize.checked_add(count.checked_mul(40).ok_or_else(corrupt)?).ok_or_else(corrupt)?;
        if bytes.len() != expected {
            return Err(corrupt());
        }
        let mut entries = Vec::with_capacity(count);
        let mut off = 6usize;
        for _ in 0..count {
            let f64_at = |o: usize| -> Result<f64> {
                let s: [u8; 8] = bytes.get(o..o + 8).and_then(|b| b.try_into().ok()).ok_or_else(corrupt)?;
                Ok(f64::from_le_bytes(s))
            };
            let u64_at = |o: usize| -> Result<u64> {
                let s: [u8; 8] = bytes.get(o..o + 8).and_then(|b| b.try_into().ok()).ok_or_else(corrupt)?;
                Ok(u64::from_le_bytes(s))
            };
            let bounds = Bounds2D {
                min_x: f64_at(off)?,
                min_y: f64_at(off + 8)?,
                max_x: f64_at(off + 16)?,
                max_y: f64_at(off + 24)?,
            };
            let ptr = u64_at(off + 32)?;
            entries.push(GistEntry { bounds, ptr });
            off += 40;
        }
        Ok(GistNode { is_leaf, entries })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct GistMeta {
    root: u64,
    next_id: u64,
    count: u64,
}

impl GistMeta {
    fn encode(self) -> [u8; 25] {
        let mut out = [0u8; 25];
        out[0] = META_VERSION;
        out[1..9].copy_from_slice(&self.root.to_le_bytes());
        out[9..17].copy_from_slice(&self.next_id.to_le_bytes());
        out[17..25].copy_from_slice(&self.count.to_le_bytes());
        out
    }

    fn decode(bytes: &[u8]) -> Result<GistMeta> {
        let corrupt = || PgError::corruption("invalid GiST metadata");
        if bytes.len() != 25 || bytes[0] != META_VERSION {
            return Err(corrupt());
        }
        let u64_at = |o: usize| -> Result<u64> {
            let s: [u8; 8] = bytes.get(o..o + 8).and_then(|b| b.try_into().ok()).ok_or_else(corrupt)?;
            Ok(u64::from_le_bytes(s))
        };
        Ok(GistMeta { root: u64_at(1)?, next_id: u64_at(9)?, count: u64_at(17)? })
    }
}

fn meta_key(index_oid: Oid, col: u8) -> [u8; 7] {
    let oid = index_oid.to_be_bytes();
    [oid[0], oid[1], oid[2], oid[3], col, b'G', b'M']
}

fn node_key(index_oid: Oid, col: u8, node_id: u64) -> [u8; 15] {
    let oid = index_oid.to_be_bytes();
    let nid = node_id.to_be_bytes();
    [
        oid[0], oid[1], oid[2], oid[3], col, b'G', b'N',
        nid[0], nid[1], nid[2], nid[3], nid[4], nid[5], nid[6], nid[7],
    ]
}

fn read_meta(kv: &dyn KvRead, index_oid: Oid, col: u8) -> Result<GistMeta> {
    match kv.get(&meta_key(index_oid, col))? {
        Some(bytes) => GistMeta::decode(&bytes),
        None => Ok(GistMeta { root: 0, next_id: 1, count: 0 }),
    }
}

fn write_meta(kv: &mut dyn KvWrite, index_oid: Oid, col: u8, meta: GistMeta) -> Result<()> {
    kv.put(&meta_key(index_oid, col), &meta.encode())
}

fn read_node(kv: &dyn KvRead, index_oid: Oid, col: u8, node_id: u64) -> Result<GistNode> {
    let bytes = kv
        .get(&node_key(index_oid, col, node_id))?
        .ok_or_else(|| PgError::corruption(format!("missing GiST node {node_id}")))?;
    GistNode::decode(&bytes)
}

fn write_node(kv: &mut dyn KvWrite, index_oid: Oid, col: u8, node_id: u64, node: &GistNode) -> Result<()> {
    kv.put(&node_key(index_oid, col, node_id), &node.encode())
}

/// Bulk-build a balanced R-tree via Sort-Tile-Recursive (STR) packing for minimal MBR overlap.
pub fn bulk_build(
    kv: &mut dyn KvWrite,
    index_oid: Oid,
    col: u8,
    items: &[(Bounds2D, u64)],
) -> Result<()> {
    if items.is_empty() {
        return write_meta(kv, index_oid, col, GistMeta { root: 0, next_id: 1, count: 0 });
    }
    let mut entries: Vec<GistEntry> = items.iter().map(|&(bounds, ptr)| GistEntry { bounds, ptr }).collect();
    let mut next_id = 1u64;
    let mut is_leaf = true;
    loop {
        let count = entries.len();
        if count <= MAX_ENTRIES {
            let root = next_id;
            next_id += 1;
            write_node(kv, index_oid, col, root, &GistNode { is_leaf, entries })?;
            return write_meta(kv, index_oid, col, GistMeta { root, next_id, count: items.len() as u64 });
        }
        let num_nodes = count.div_ceil(MAX_ENTRIES);
        let slices = (num_nodes as f64).sqrt().ceil() as usize;
        let slice_cap = slices.max(1) * MAX_ENTRIES;
        entries.sort_unstable_by(|a, b| TotalF64(a.bounds.center().0).cmp(&TotalF64(b.bounds.center().0)));
        let mut next_level = Vec::with_capacity(num_nodes);
        for slice in entries.chunks_mut(slice_cap) {
            slice.sort_unstable_by(|a, b| TotalF64(a.bounds.center().1).cmp(&TotalF64(b.bounds.center().1)));
            for group in slice.chunks(MAX_ENTRIES) {
                let Some(mbr) = group.iter().map(|e| e.bounds).reduce(Bounds2D::union) else { continue };
                let id = next_id;
                next_id += 1;
                write_node(kv, index_oid, col, id, &GistNode { is_leaf, entries: group.to_vec() })?;
                next_level.push(GistEntry { bounds: mbr, ptr: id });
            }
        }
        entries = next_level;
        is_leaf = false;
    }
}

/// Insert one `(bounds, rowid)` entry into the R-tree with minimum area enlargement and quadratic
/// split on overflow.
pub fn insert(kv: &mut dyn KvWrite, index_oid: Oid, col: u8, bounds: Bounds2D, rowid: u64) -> Result<()> {
    let mut meta = read_meta(kv, index_oid, col)?;
    let entry = GistEntry { bounds, ptr: rowid };
    if meta.root == 0 {
        let root = meta.next_id;
        meta.next_id += 1;
        write_node(kv, index_oid, col, root, &GistNode { is_leaf: true, entries: vec![entry] })?;
        meta.root = root;
        meta.count = 1;
        return write_meta(kv, index_oid, col, meta);
    }
    let split = insert_rec(kv, index_oid, col, meta.root, entry, &mut meta.next_id)?;
    if let Some((left_mbr, right_mbr, right_id)) = split {
        let new_root = meta.next_id;
        meta.next_id += 1;
        let root_node = GistNode {
            is_leaf: false,
            entries: vec![
                GistEntry { bounds: left_mbr, ptr: meta.root },
                GistEntry { bounds: right_mbr, ptr: right_id },
            ],
        };
        write_node(kv, index_oid, col, new_root, &root_node)?;
        meta.root = new_root;
    }
    meta.count = meta.count.saturating_add(1);
    write_meta(kv, index_oid, col, meta)
}

fn insert_rec(
    kv: &mut dyn KvWrite,
    index_oid: Oid,
    col: u8,
    node_id: u64,
    entry: GistEntry,
    next_id: &mut u64,
) -> Result<Option<(Bounds2D, Bounds2D, u64)>> {
    let mut node = read_node(kv, index_oid, col, node_id)?;
    if node.is_leaf {
        node.entries.push(entry);
    } else {
        // Choose child with smallest enlargement, breaking ties by smallest area.
        let mut best_idx = 0usize;
        let mut best_key = (TotalF64(f64::INFINITY), TotalF64(f64::INFINITY));
        for (i, e) in node.entries.iter().enumerate() {
            let key = (TotalF64(e.bounds.enlargement(entry.bounds)), TotalF64(e.bounds.area()));
            if key < best_key {
                best_key = key;
                best_idx = i;
            }
        }
        let child_id = node.entries[best_idx].ptr;
        if let Some((left_mbr, right_mbr, right_id)) = insert_rec(kv, index_oid, col, child_id, entry, next_id)? {
            node.entries[best_idx].bounds = left_mbr;
            node.entries.push(GistEntry { bounds: right_mbr, ptr: right_id });
        } else {
            node.entries[best_idx].bounds = node.entries[best_idx].bounds.union(entry.bounds);
        }
    }
    if node.entries.len() <= MAX_ENTRIES {
        write_node(kv, index_oid, col, node_id, &node)?;
        return Ok(None);
    }
    let (left, right) = split_entries(node.entries);
    let left_mbr = left.iter().map(|e| e.bounds).reduce(Bounds2D::union).unwrap_or(entry.bounds);
    let right_mbr = right.iter().map(|e| e.bounds).reduce(Bounds2D::union).unwrap_or(entry.bounds);
    let right_id = *next_id;
    *next_id += 1;
    write_node(kv, index_oid, col, node_id, &GistNode { is_leaf: node.is_leaf, entries: left })?;
    write_node(kv, index_oid, col, right_id, &GistNode { is_leaf: node.is_leaf, entries: right })?;
    Ok(Some((left_mbr, right_mbr, right_id)))
}

/// Quadratic R-tree split choosing the pair with maximum wasted area as seeds.
fn split_entries(mut entries: Vec<GistEntry>) -> (Vec<GistEntry>, Vec<GistEntry>) {
    let n = entries.len();
    let mut seed_a = 0usize;
    let mut seed_b = 1.min(n - 1);
    let mut worst_waste = TotalF64(f64::NEG_INFINITY);
    for i in 0..n {
        for j in (i + 1)..n {
            let waste = entries[i].bounds.union(entries[j].bounds).area()
                - entries[i].bounds.area()
                - entries[j].bounds.area();
            if TotalF64(waste) > worst_waste {
                worst_waste = TotalF64(waste);
                seed_a = i;
                seed_b = j;
            }
        }
    }
    let b_entry = entries.swap_remove(seed_b);
    let a_entry = entries.swap_remove(seed_a);
    let mut left = vec![a_entry];
    let mut right = vec![b_entry];
    let mut left_mbr = a_entry.bounds;
    let mut right_mbr = b_entry.bounds;
    let min_side = MIN_ENTRIES.min(n / 2);

    while !entries.is_empty() {
        let rem = entries.len();
        if left.len() + rem == min_side {
            left.extend(entries);
            break;
        }
        if right.len() + rem == min_side {
            right.extend(entries);
            break;
        }
        let e = entries.pop();
        let Some(e) = e else { break };
        let enl_l = left_mbr.enlargement(e.bounds);
        let enl_r = right_mbr.enlargement(e.bounds);
        let to_left = match TotalF64(enl_l).cmp(&TotalF64(enl_r)) {
            Ordering::Less => true,
            Ordering::Greater => false,
            Ordering::Equal => TotalF64(left_mbr.area()) <= TotalF64(right_mbr.area()),
        };
        if to_left {
            left_mbr = left_mbr.union(e.bounds);
            left.push(e);
        } else {
            right_mbr = right_mbr.union(e.bounds);
            right.push(e);
        }
    }
    (left, right)
}

/// Delete `(bounds, rowid)` by descending only into branches whose MBR intersects `bounds`.
pub fn delete(kv: &mut dyn KvWrite, index_oid: Oid, col: u8, bounds: Bounds2D, rowid: u64) -> Result<bool> {
    let mut meta = read_meta(kv, index_oid, col)?;
    if meta.root == 0 {
        return Ok(false);
    }
    let (removed, new_mbr) = delete_rec(kv, index_oid, col, meta.root, bounds, rowid)?;
    if removed {
        meta.count = meta.count.saturating_sub(1);
        if new_mbr.is_none() {
            meta.root = 0;
        }
        write_meta(kv, index_oid, col, meta)?;
    }
    Ok(removed)
}

fn delete_rec(
    kv: &mut dyn KvWrite,
    index_oid: Oid,
    col: u8,
    node_id: u64,
    target: Bounds2D,
    rowid: u64,
) -> Result<(bool, Option<Bounds2D>)> {
    let mut node = read_node(kv, index_oid, col, node_id)?;
    if node.is_leaf {
        let Some(pos) = node.entries.iter().position(|e| e.ptr == rowid && e.bounds == target) else {
            return Ok((false, node.mbr()));
        };
        node.entries.swap_remove(pos);
        if node.entries.is_empty() {
            kv.delete(&node_key(index_oid, col, node_id))?;
            return Ok((true, None));
        }
        write_node(kv, index_oid, col, node_id, &node)?;
        return Ok((true, node.mbr()));
    }
    for i in 0..node.entries.len() {
        if !node.entries[i].bounds.intersects(target) && !node.entries[i].bounds.has_nan() {
            continue;
        }
        let child_id = node.entries[i].ptr;
        let (removed, child_mbr) = delete_rec(kv, index_oid, col, child_id, target, rowid)?;
        if removed {
            match child_mbr {
                Some(mbr) => node.entries[i].bounds = mbr,
                None => {
                    node.entries.swap_remove(i);
                }
            }
            if node.entries.is_empty() {
                kv.delete(&node_key(index_oid, col, node_id))?;
                return Ok((true, None));
            }
            write_node(kv, index_oid, col, node_id, &node)?;
            return Ok((true, node.mbr()));
        }
    }
    Ok((false, node.mbr()))
}

/// Depth-first pruned GiST tree traversal for `pred`. Skips every internal subtree whose MBR fails
/// `pred.internal_consistent`. Returns candidate rowids and traversal counters.
pub fn search(kv: &dyn KvRead, index_oid: Oid, col: u8, pred: BoxPredicate) -> Result<(Vec<u64>, GistStats)> {
    let meta = read_meta(kv, index_oid, col)?;
    let mut stats = GistStats::default();
    if meta.root == 0 {
        return Ok((Vec::new(), stats));
    }
    let mut out = Vec::new();
    let mut stack = vec![meta.root];
    while let Some(node_id) = stack.pop() {
        let node = read_node(kv, index_oid, col, node_id)?;
        if node.is_leaf {
            stats.leaves_visited += 1;
            for e in node.entries {
                if pred.leaf_consistent(e.bounds) {
                    out.push(e.ptr);
                }
            }
        } else {
            stats.internal_visited += 1;
            for e in node.entries {
                if pred.internal_consistent(e.bounds) {
                    stack.push(e.ptr);
                } else {
                    stats.internal_pruned += 1;
                }
            }
        }
    }
    stats.candidates = out.len() as u64;
    Ok((out, stats))
}

#[derive(Clone, Copy, Debug)]
struct KnnItem {
    dist_sq: TotalF64,
    is_leaf_entry: bool,
    ptr: u64,
}

impl PartialEq for KnnItem {
    fn eq(&self, other: &Self) -> bool {
        self.dist_sq == other.dist_sq && self.is_leaf_entry == other.is_leaf_entry && self.ptr == other.ptr
    }
}

impl Eq for KnnItem {}

impl PartialOrd for KnnItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for KnnItem {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reverse order for min-heap behavior inside `BinaryHeap`.
        other
            .dist_sq
            .cmp(&self.dist_sq)
            .then_with(|| self.is_leaf_entry.cmp(&other.is_leaf_entry))
            .then_with(|| other.ptr.cmp(&self.ptr))
    }
}

/// Best-first branch-and-bound k-nearest-neighbor traversal (`ORDER BY col <-> point LIMIT k`).
pub fn search_knn(
    kv: &dyn KvRead,
    index_oid: Oid,
    col: u8,
    qx: f64,
    qy: f64,
    limit: usize,
) -> Result<(Vec<(u64, f64)>, GistStats)> {
    let meta = read_meta(kv, index_oid, col)?;
    let mut stats = GistStats::default();
    if meta.root == 0 || limit == 0 {
        return Ok((Vec::new(), stats));
    }
    let mut heap = BinaryHeap::new();
    heap.push(KnnItem { dist_sq: TotalF64(0.0), is_leaf_entry: false, ptr: meta.root });
    let mut out = Vec::with_capacity(limit.min(64));
    while let Some(item) = heap.pop() {
        if item.is_leaf_entry {
            out.push((item.ptr, item.dist_sq.0.sqrt()));
            if out.len() >= limit {
                break;
            }
            continue;
        }
        let node = read_node(kv, index_oid, col, item.ptr)?;
        if node.is_leaf {
            stats.leaves_visited += 1;
            for e in node.entries {
                heap.push(KnnItem {
                    dist_sq: TotalF64(e.bounds.min_distance_sq(qx, qy)),
                    is_leaf_entry: true,
                    ptr: e.ptr,
                });
            }
        } else {
            stats.internal_visited += 1;
            for e in node.entries {
                heap.push(KnnItem {
                    dist_sq: TotalF64(e.bounds.min_distance_sq(qx, qy)),
                    is_leaf_entry: false,
                    ptr: e.ptr,
                });
            }
        }
    }
    stats.candidates = out.len() as u64;
    Ok((out, stats))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memtxn::MemTxn;

    #[test]
    fn gist_rtree_prunes_distant_subtrees_and_finds_exact_matches() {
        let mut kv = MemTxn::new();
        let items: Vec<(Bounds2D, u64)> = (0..100u64)
            .flat_map(|x| {
                (0..100u64).map(move |y| {
                    let rowid = x * 100 + y + 1;
                    (Bounds2D::point(x as f64, y as f64), rowid)
                })
            })
            .collect();
        bulk_build(&mut kv, 20001, 0, &items).unwrap();

        let query = Bounds2D { min_x: 10.0, min_y: 10.0, max_x: 12.0, max_y: 12.0 };
        let (mut found, stats) = search(&kv, 20001, 0, BoxPredicate::Overlaps(query)).unwrap();
        found.sort_unstable();
        assert_eq!(found.len(), 9);
        assert!(stats.internal_pruned > 0, "expected GiST internal subtree pruning: {stats:?}");
        assert!(stats.leaves_visited < 20, "expected pruned leaf reads, visited {}", stats.leaves_visited);

        let (knn, knn_stats) = search_knn(&kv, 20001, 0, 50.0, 50.0, 1).unwrap();
        assert_eq!(knn.len(), 1);
        assert_eq!(knn[0].0, 50 * 100 + 50 + 1);
        assert_eq!(knn[0].1, 0.0);
        assert!(knn_stats.leaves_visited < 10, "expected branch-and-bound KNN, visited {}", knn_stats.leaves_visited);

        assert!(delete(&mut kv, 20001, 0, Bounds2D::point(10.0, 10.0), 10 * 100 + 10 + 1).unwrap());
        let (after, _) = search(&kv, 20001, 0, BoxPredicate::Overlaps(query)).unwrap();
        assert_eq!(after.len(), 8);
    }
}
