//! B+tree node layout (STORE-05). Lease STO-05 (`leaf_spans`, `internal_spans`, `LeafNode::encode`,
//! `InternalNode::encode`). Everything else here is implemented.
//!
//! # Leaf node payload (CONTRACT, little-endian; page kind = Leaf)
//! ```text
//! 0      2  nkeys  (u16)
//! 2      2  level  (u16) = 0
//! 4   2*n   slot[i] (u16) = offset of cell i from payload start; cells in ascending key order
//! ...       cells, packed back-to-back right after the slot array, in slot order:
//!           key_len u16 | vtag u8 | vlen u32 | key[key_len] | vbytes
//!           vtag 0 (inline):   vbytes = value[vlen]
//!           vtag 1 (overflow): vbytes = first overflow PageId u64 (8 bytes); vlen = total value length
//! payload_len = end of last cell
//! ```
//! # Internal node payload (CONTRACT; page kind = Internal)
//! ```text
//! 0      2  nkeys (u16) >= 1   (number of separator keys; children = nkeys + 1)
//! 2      2  level (u16) >= 1   (children have level - 1; leaves are level 0)
//! 4      8  child0 (PageId u64) leftmost child
//! 12  2*n   slot[i] (u16) offsets of cells
//! ...       cells: key_len u16 | child u64 | key[key_len]      (cell i = (key_i, child_{i+1}))
//! ```
//! Routing invariant: keys in subtree child_0 < key_0 <= keys in child_1 < key_1 <= ... ; i.e. the
//! child for `k` is index `#{i : key_i <= k}`. Separators are the full first key of the right
//! subtree at split time (no suffix truncation in format v1).
//!
//! # Size rules (CONTRACT)
//! - `max_key_len(ps) = ps/4 - 64` (8192 → 1984). A longer key is stored under a stand-in of one byte
//!   more (`btree::long_key`); no key in a node is longer than that.
//! - values with `len > max_inline_value(ps) = ps/4` (8192 → 2048) are stored in overflow chains.
//! - Hence every leaf cell (incl. its slot) is <= ps/2 - 55, so any two cells fit one leaf, and
//!   every internal cell is <= ps/4 - 52, so >= 3 separators fit one internal node.
//! - Node capacity = `payload_capacity(ps)` = ps - 32. Underflow threshold = capacity / 4.
use crate::error;
use crate::format::consts::{payload_capacity, PageKind};
use crate::format::page::Page;
use crate::pager::PageSink;
use pgarbor_common::{PageId, PgError, Result};

// CONTRACT
pub const LEAF_HEADER_LEN: usize = 4;
// CONTRACT
pub const INTERNAL_HEADER_LEN: usize = 12;
// CONTRACT
pub const SLOT_LEN: usize = 2;
// CONTRACT
pub const LEAF_CELL_OVERHEAD: usize = 7;
// CONTRACT
pub const INTERNAL_CELL_OVERHEAD: usize = 10;
// CONTRACT
pub const OVERFLOW_REF_LEN: usize = 8;
// CONTRACT
pub const VTAG_INLINE: u8 = 0;
// CONTRACT
pub const VTAG_OVERFLOW: u8 = 1;

// CONTRACT
/// Largest key a tree accepts for this page size.
pub fn max_key_len(page_size: u32) -> usize {
    page_size as usize / 4 - 64
}
// CONTRACT
/// Largest value stored inline in a leaf; longer values go to overflow pages.
pub fn max_inline_value(page_size: u32) -> usize {
    page_size as usize / 4
}
// CONTRACT
pub fn node_capacity(page_size: u32) -> usize {
    payload_capacity(page_size)
}
// CONTRACT
/// A non-root node whose `encoded_len` is below this is rebalanced on delete.
pub fn underflow_threshold(page_size: u32) -> usize {
    node_capacity(page_size) / 4
}

// CONTRACT
/// A leaf value as stored in a cell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LeafValue {
    Inline(Vec<u8>),
    Overflow { first: PageId, len: u32 },
}

impl LeafValue {
    /// Bytes this value occupies inside the cell (inline length or 8).
    pub fn stored_len(&self) -> usize {
        match self {
            LeafValue::Inline(v) => v.len(),
            LeafValue::Overflow { .. } => OVERFLOW_REF_LEN,
        }
    }
    /// Logical value length.
    pub fn value_len(&self) -> u64 {
        match self {
            LeafValue::Inline(v) => v.len() as u64,
            LeafValue::Overflow { len, .. } => *len as u64,
        }
    }
}

// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeafEntry {
    pub key: Vec<u8>,
    pub value: LeafValue,
}

impl LeafEntry {
    /// Cell bytes + slot.
    pub fn encoded_len(&self) -> usize {
        SLOT_LEN + LEAF_CELL_OVERHEAD + self.key.len() + self.value.stored_len()
    }
}

// CONTRACT
/// Owned, decoded leaf (used by mutation paths).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LeafNode {
    pub entries: Vec<LeafEntry>,
}

impl LeafNode {
    pub fn encoded_len(&self) -> usize {
        LEAF_HEADER_LEN + self.entries.iter().map(LeafEntry::encoded_len).sum::<usize>()
    }
    /// Binary search by key (bytewise): `Ok(i)` found, `Err(i)` insertion point.
    pub fn search(&self, key: &[u8]) -> std::result::Result<usize, usize> {
        self.entries.binary_search_by(|e| e.key.as_slice().cmp(key))
    }
    /// Encode to a payload per the layout above. Errors: `PgError::internal("leaf node overflow:
    /// <len> bytes exceeds capacity <cap>")` if `encoded_len() > node_capacity(page_size)`;
    /// `PgError::internal` if a key exceeds u16 or entries are not strictly ascending
    /// (debug-quality checks; callers guarantee both).
    pub fn encode(&self, page_size: u32) -> Result<Vec<u8>> {
        let cap = node_capacity(page_size);
        let total = self.encoded_len();
        if total > cap {
            return Err(PgError::internal(format!("leaf node overflow: {total} bytes exceeds capacity {cap}")));
        }
        let nkeys = u16::try_from(self.entries.len())
            .map_err(|_| PgError::internal(format!("leaf node has {} entries, more than u16 allows", self.entries.len())))?;
        let mut out: Vec<u8> = Vec::with_capacity(total);
        out.extend_from_slice(&nkeys.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // level
        let slots_at = out.len();
        out.resize(slots_at + SLOT_LEN * self.entries.len(), 0);
        let mut prev: Option<&[u8]> = None;
        for (i, e) in self.entries.iter().enumerate() {
            let key = e.key.as_slice();
            if let Some(p) = prev
                && p >= key {
                    return Err(PgError::internal(format!("leaf keys out of order at entry {i}")));
                }
            prev = Some(key);
            let cell_at = out.len();
            let off = u16::try_from(cell_at)
                .map_err(|_| PgError::internal(format!("leaf cell offset {cell_at} exceeds u16")))?;
            let slot = slots_at + SLOT_LEN * i;
            out[slot..slot + SLOT_LEN].copy_from_slice(&off.to_le_bytes());
            let key_len = u16::try_from(key.len())
                .map_err(|_| PgError::internal(format!("leaf key length {} exceeds u16", key.len())))?;
            out.extend_from_slice(&key_len.to_le_bytes());
            match &e.value {
                LeafValue::Inline(v) => {
                    let vlen = u32::try_from(v.len())
                        .map_err(|_| PgError::internal(format!("leaf value length {} exceeds u32", v.len())))?;
                    out.push(VTAG_INLINE);
                    out.extend_from_slice(&vlen.to_le_bytes());
                    out.extend_from_slice(key);
                    out.extend_from_slice(v);
                }
                LeafValue::Overflow { first, len } => {
                    if first.is_none() {
                        return Err(PgError::internal("overflow leaf value has a null first page"));
                    }
                    out.push(VTAG_OVERFLOW);
                    out.extend_from_slice(&len.to_le_bytes());
                    out.extend_from_slice(key);
                    out.extend_from_slice(&first.0.to_le_bytes());
                }
            }
        }
        debug_assert_eq!(out.len(), total);
        Ok(out)
    }
    /// Decode from a verified page payload (implemented via `leaf_spans`).
    pub fn decode(id: PageId, payload: &[u8]) -> Result<LeafNode> {
        Ok(LeafView::parse(id, payload)?.to_owned_node())
    }
}

// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InternalEntry {
    /// Separator: smallest key that routes to `child`.
    pub key: Vec<u8>,
    pub child: PageId,
}

impl InternalEntry {
    pub fn encoded_len(&self) -> usize {
        SLOT_LEN + INTERNAL_CELL_OVERHEAD + self.key.len()
    }
}

// CONTRACT
/// Owned, decoded internal node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InternalNode {
    pub level: u16,
    pub first_child: PageId,
    pub entries: Vec<InternalEntry>,
}

impl InternalNode {
    pub fn encoded_len(&self) -> usize {
        INTERNAL_HEADER_LEN + self.entries.iter().map(InternalEntry::encoded_len).sum::<usize>()
    }
    pub fn num_children(&self) -> usize {
        self.entries.len() + 1
    }
    /// Child index for `key`: number of separators `<= key`.
    pub fn child_index(&self, key: &[u8]) -> usize {
        self.entries.partition_point(|e| e.key.as_slice() <= key)
    }
    /// Child pointer `i` (0 = first_child). Caller guarantees `i < num_children()`.
    pub fn child_at(&self, i: usize) -> PageId {
        if i == 0 { self.first_child } else { self.entries[i - 1].child }
    }
    /// Replace child pointer `i`.
    pub fn set_child(&mut self, i: usize, id: PageId) {
        if i == 0 {
            self.first_child = id
        } else {
            self.entries[i - 1].child = id
        }
    }
    pub fn children(&self) -> Vec<PageId> {
        let mut v = Vec::with_capacity(self.num_children());
        v.push(self.first_child);
        v.extend(self.entries.iter().map(|e| e.child));
        v
    }
    /// Encode per the layout. Errors: overflow / empty `entries` / level 0 → `PgError::internal`.
    pub fn encode(&self, page_size: u32) -> Result<Vec<u8>> {
        if self.level == 0 {
            return Err(PgError::internal("internal node with level 0"));
        }
        if self.entries.is_empty() {
            return Err(PgError::internal("internal node without separators"));
        }
        if self.first_child.is_none() {
            return Err(PgError::internal("null child pointer at 0"));
        }
        let cap = node_capacity(page_size);
        let total = self.encoded_len();
        if total > cap {
            return Err(PgError::internal(format!("internal node overflow: {total} bytes exceeds capacity {cap}")));
        }
        let nkeys = u16::try_from(self.entries.len())
            .map_err(|_| PgError::internal(format!("internal node has {} separators, more than u16 allows", self.entries.len())))?;
        let mut out: Vec<u8> = Vec::with_capacity(total);
        out.extend_from_slice(&nkeys.to_le_bytes());
        out.extend_from_slice(&self.level.to_le_bytes());
        out.extend_from_slice(&self.first_child.0.to_le_bytes());
        let slots_at = out.len();
        out.resize(slots_at + SLOT_LEN * self.entries.len(), 0);
        let mut prev: Option<&[u8]> = None;
        for (i, e) in self.entries.iter().enumerate() {
            let key = e.key.as_slice();
            if let Some(p) = prev
                && p >= key {
                    return Err(PgError::internal(format!("internal keys out of order at entry {i}")));
                }
            prev = Some(key);
            if e.child.is_none() {
                return Err(PgError::internal(format!("null child pointer at {}", i + 1)));
            }
            let cell_at = out.len();
            let off = u16::try_from(cell_at)
                .map_err(|_| PgError::internal(format!("internal cell offset {cell_at} exceeds u16")))?;
            let slot = slots_at + SLOT_LEN * i;
            out[slot..slot + SLOT_LEN].copy_from_slice(&off.to_le_bytes());
            let key_len = u16::try_from(key.len())
                .map_err(|_| PgError::internal(format!("internal key length {} exceeds u16", key.len())))?;
            out.extend_from_slice(&key_len.to_le_bytes());
            out.extend_from_slice(&e.child.0.to_le_bytes());
            out.extend_from_slice(key);
        }
        debug_assert_eq!(out.len(), total);
        Ok(out)
    }
    /// Decode from a verified payload (implemented via `internal_spans`).
    pub fn decode(id: PageId, payload: &[u8]) -> Result<InternalNode> {
        Ok(InternalView::parse(id, payload)?.to_owned_node())
    }
}

// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Node {
    Leaf(LeafNode),
    Internal(InternalNode),
}

// CONTRACT
/// Decode a verified page into a node; non-node kinds → `error::invalid_page(id, "expected a
/// b-tree node, found <kind> page")`.
pub fn decode_node(page: &Page) -> Result<Node> {
    match page.kind {
        PageKind::Leaf => Ok(Node::Leaf(LeafNode::decode(page.id, &page.payload)?)),
        PageKind::Internal => Ok(Node::Internal(InternalNode::decode(page.id, &page.payload)?)),
        k => Err(error::invalid_page(page.id, format!("expected a b-tree node, found {} page", k.name()))),
    }
}

// CONTRACT
/// Encode a node, returning its page kind.
pub fn encode_node(node: &Node, page_size: u32) -> Result<(PageKind, Vec<u8>)> {
    match node {
        Node::Leaf(l) => Ok((PageKind::Leaf, l.encode(page_size)?)),
        Node::Internal(n) => Ok((PageKind::Internal, n.encode(page_size)?)),
    }
}

// CONTRACT
/// Copy-on-write a node: encode + `sink.cow_write(old, ..)`. `old` may be NONE (fresh page).
pub fn write_node(sink: &mut dyn PageSink, old: PageId, node: &Node) -> Result<PageId> {
    let (kind, payload) = encode_node(node, sink.page_size())?;
    sink.cow_write(old, kind, payload)
}

// CONTRACT
/// Location of one leaf cell inside a payload (byte offsets into the payload).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LeafSpan {
    pub key_start: u32,
    pub key_len: u32,
    pub vtag: u8,
    /// Offset of vbytes (inline value or 8-byte overflow PageId).
    pub val_start: u32,
    /// Inline: value length. Overflow: total logical length.
    pub vlen: u32,
}

// CONTRACT
/// Location of one internal cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InternalSpan {
    pub key_start: u32,
    pub key_len: u32,
    pub child: PageId,
}

// CONTRACT
/// Parse + validate a leaf payload into cell spans. All failures are
/// `error::invalid_page(id, <reason>)` (XX001) — never panic on any input bytes. Checks:
/// payload shorter than header/slot array ("truncated leaf header"); level != 0
/// ("leaf with level <l>"); slot offset < header+slots or cell header/key/value past payload end
/// ("cell <i> out of bounds"); vtag not 0/1 ("cell <i> has unknown value tag <t>"); overflow
/// cell whose 8-byte first PageId is 0 ("cell <i> has null overflow pointer"); keys not strictly
/// ascending ("keys out of order at cell <i>"). `nkeys == 0` is accepted (doctor reports it).
/// Whether an overflow `vlen` exceeds `max_inline_value` is NOT checked here (doctor does).
/// Example: payload `[1,0, 0,0, 6,0, 1,0, 0, 1,0,0,0, b'k', b'v']` → one span: key "k" at 13,
/// inline value "v" at 14 (nkeys=1, level=0, slot0=6, key_len=1, vtag=0, vlen=1).
/// Parse + validate a leaf payload into a reusable `spans` buffer. All failures are
/// `error::invalid_page(id, <reason>)` (XX001) — never panic on any input bytes.
/// Validate a leaf header and slot-array bounds, returning `(nkeys, slots_end)`.
#[inline(always)]
pub(crate) fn leaf_header(id: PageId, payload: &[u8]) -> Result<(usize, usize)> {
    if payload.len() < LEAF_HEADER_LEN {
        return Err(error::invalid_page(id, "truncated leaf header"));
    }
    let nkeys = u16::from_le_bytes([payload[0], payload[1]]) as usize;
    let level = u16::from_le_bytes([payload[2], payload[3]]);
    if level != 0 {
        return Err(error::invalid_page(id, format!("leaf with level {level}")));
    }
    let slots_end = LEAF_HEADER_LEN + nkeys * SLOT_LEN;
    if payload.len() < slots_end {
        return Err(error::invalid_page(id, "truncated leaf header"));
    }
    Ok((nkeys, slots_end))
}

/// Validate and decode the span for a single leaf cell `i` (`i < nkeys`).
#[inline(always)]
pub(crate) fn leaf_cell_at(id: PageId, payload: &[u8], slots_end: usize, i: usize, payload_fits_u32: bool) -> Result<LeafSpan> {
    let slot_at = LEAF_HEADER_LEN + i * SLOT_LEN;
    let off = u16::from_le_bytes([payload[slot_at], payload[slot_at + 1]]) as usize;
    if off < slots_end {
        return Err(cell_oob(id, i));
    }
    let cell = payload.get(off..).ok_or_else(|| cell_oob(id, i))?;
    if cell.len() < LEAF_CELL_OVERHEAD {
        return Err(cell_oob(id, i));
    }
    let key_len = u16::from_le_bytes([cell[0], cell[1]]) as usize;
    let vtag = cell[2];
    let vlen = u32::from_le_bytes([cell[3], cell[4], cell[5], cell[6]]);
    let key_end_rel = LEAF_CELL_OVERHEAD + key_len;
    if cell.len() < key_end_rel {
        return Err(cell_oob(id, i));
    }
    if vtag == VTAG_INLINE {
        let val_end_rel = key_end_rel.checked_add(vlen as usize).ok_or_else(|| cell_oob(id, i))?;
        if cell.len() < val_end_rel {
            return Err(cell_oob(id, i));
        }
    } else if vtag == VTAG_OVERFLOW {
        let val_end_rel = key_end_rel.checked_add(OVERFLOW_REF_LEN).ok_or_else(|| cell_oob(id, i))?;
        if cell.len() < val_end_rel {
            return Err(cell_oob(id, i));
        }
        let first = u64::from_le_bytes([
            cell[key_end_rel],
            cell[key_end_rel + 1],
            cell[key_end_rel + 2],
            cell[key_end_rel + 3],
            cell[key_end_rel + 4],
            cell[key_end_rel + 5],
            cell[key_end_rel + 6],
            cell[key_end_rel + 7],
        ]);
        if first == 0 {
            return Err(error::invalid_page(id, format!("cell {i} has null overflow pointer")));
        }
    } else {
        return Err(error::invalid_page(id, format!("cell {i} has unknown value tag {vtag}")));
    }
    let key_start = off + LEAF_CELL_OVERHEAD;
    let val_start = off + key_end_rel;
    if payload_fits_u32 {
        Ok(LeafSpan {
            key_start: key_start as u32,
            key_len: key_len as u32,
            vtag,
            val_start: val_start as u32,
            vlen,
        })
    } else {
        Ok(LeafSpan {
            key_start: span_u32(key_start, id, i)?,
            key_len: key_len as u32,
            vtag,
            val_start: span_u32(val_start, id, i)?,
            vlen,
        })
    }
}

/// Binary-search `slot[lo..nkeys]` directly for `key`, validating every probed cell (slot bounds,
/// cell bounds, vtag, null overflow pointer, and strict ascending order among probed keys).
/// If `lo_bound` is provided, the caller guarantees `lo_bound < key`.
fn leaf_find_cell_direct_from<'a>(
    id: PageId,
    payload: &'a [u8],
    slots_end: usize,
    mut lo: usize,
    mut hi: usize,
    mut lo_key: Option<&'a [u8]>,
    key: &[u8],
) -> Result<Option<(usize, LeafSpan)>> {
    let payload_fits_u32 = payload.len() <= u32::MAX as usize;
    let mut hi_key: Option<&'a [u8]> = None;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let span = leaf_cell_at(id, payload, slots_end, mid, payload_fits_u32)?;
        let mid_key = span_key(payload, &span);
        match mid_key.cmp(key) {
            std::cmp::Ordering::Equal => return Ok(Some((mid, span))),
            std::cmp::Ordering::Less => {
                if let Some(lk) = lo_key
                    && mid_key <= lk
                {
                    return Err(error::invalid_page(id, format!("keys out of order at cell {mid}")));
                }
                lo_key = Some(mid_key);
                lo = mid + 1;
            }
            std::cmp::Ordering::Greater => {
                if let Some(hk) = hi_key
                    && mid_key >= hk
                {
                    return Err(error::invalid_page(id, format!("keys out of order at cell {mid}")));
                }
                hi_key = Some(mid_key);
                hi = mid;
            }
        }
    }
    Ok(None)
}

/// Direct O(log N) binary-search lookup on a leaf payload using the slot array, without parsing
/// untouched cells or allocating a spans vector.
pub(crate) fn leaf_get_direct<'a>(id: PageId, payload: &'a [u8], key: &[u8]) -> Result<Option<LeafValueRef<'a>>> {
    let (nkeys, slots_end) = leaf_header(id, payload)?;
    Ok(leaf_find_cell_direct_from(id, payload, slots_end, 0, nkeys, None, key)?
        .map(|(_, span)| span_value(payload, &span)))
}

/// Outcome of attempting an in-place same-size inline leaf replace via direct slot binary search.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LeafInPlaceOutcome {
    /// Every op matched an existing inline cell with identical bytes (no page write needed).
    Unchanged,
    /// Every op matched an existing inline cell with identical value byte length; payload cloned
    /// once with only the changed value bytes overwritten.
    Replaced(Vec<u8>),
    /// Caller must fall back to the general path (insert, delete, length change, overflow,
    /// underflow, non-ascending ops, oversized page, or batch > `MAX_INPLACE_LEAF_OPS`).
    Fallback,
}

const MAX_INPLACE_LEAF_OPS: usize = 16;

/// Try applying strictly ascending inline `Put` ops in place on a leaf payload without running
/// `leaf_spans_into`, shifting slots, or re-encoding cells.
pub(crate) fn leaf_replace_same_size_inline(
    id: PageId,
    payload: &[u8],
    ops: &[(&[u8], Option<&[u8]>)],
    max_inline: usize,
    min_len: usize,
    cap: usize,
) -> Result<LeafInPlaceOutcome> {
    if ops.is_empty() {
        return Ok(LeafInPlaceOutcome::Unchanged);
    }
    let (nkeys, slots_end) = leaf_header(id, payload)?;
    if ops.len() > MAX_INPLACE_LEAF_OPS || payload.len() > cap || nkeys < ops.len() {
        return Ok(LeafInPlaceOutcome::Fallback);
    }
    if ops.len() == 1 {
        let (key, Some(val)) = ops[0] else {
            return Ok(LeafInPlaceOutcome::Fallback);
        };
        if val.len() > max_inline {
            return Ok(LeafInPlaceOutcome::Fallback);
        }
        let Some((_idx, span)) = leaf_find_cell_direct_from(id, payload, slots_end, 0, nkeys, None, key)? else {
            return Ok(LeafInPlaceOutcome::Fallback);
        };
        if span.vtag != VTAG_INLINE || span.vlen as usize != val.len() {
            return Ok(LeafInPlaceOutcome::Fallback);
        }
        let start = span.val_start as usize;
        let end = start + val.len();
        if &payload[start..end] == val {
            return Ok(LeafInPlaceOutcome::Unchanged);
        }
        if payload.len() < min_len {
            return Ok(LeafInPlaceOutcome::Fallback);
        }
        let mut out = payload.to_vec();
        out[start..end].copy_from_slice(val);
        return Ok(LeafInPlaceOutcome::Replaced(out));
    }

    let mut patches: [(usize, usize); MAX_INPLACE_LEAF_OPS] = [(0, 0); MAX_INPLACE_LEAF_OPS];
    let mut patch_count = 0usize;
    let mut lo = 0usize;
    let mut prev_key: Option<&[u8]> = None;
    for (op_idx, &(key, op_val)) in ops.iter().enumerate() {
        let Some(val) = op_val else {
            return Ok(LeafInPlaceOutcome::Fallback);
        };
        if val.len() > max_inline {
            return Ok(LeafInPlaceOutcome::Fallback);
        }
        if prev_key.is_some_and(|prev| key <= prev) {
            return Ok(LeafInPlaceOutcome::Fallback);
        }
        let Some((idx, span)) = leaf_find_cell_direct_from(id, payload, slots_end, lo, nkeys, prev_key, key)? else {
            return Ok(LeafInPlaceOutcome::Fallback);
        };
        if span.vtag != VTAG_INLINE || span.vlen as usize != val.len() {
            return Ok(LeafInPlaceOutcome::Fallback);
        }
        let start = span.val_start as usize;
        let end = start + val.len();
        if &payload[start..end] != val {
            patches[patch_count] = (start, op_idx);
            patch_count += 1;
        }
        lo = idx + 1;
        prev_key = Some(key);
    }
    if patch_count == 0 {
        return Ok(LeafInPlaceOutcome::Unchanged);
    }
    if payload.len() < min_len {
        return Ok(LeafInPlaceOutcome::Fallback);
    }
    let mut out = payload.to_vec();
    for &(start, op_idx) in &patches[..patch_count] {
        if let Some(val) = ops[op_idx].1 {
            out[start..start + val.len()].copy_from_slice(val);
        }
    }
    Ok(LeafInPlaceOutcome::Replaced(out))
}

pub(crate) fn leaf_spans_into(id: PageId, payload: &[u8], spans: &mut Vec<LeafSpan>) -> Result<()> {
    spans.clear();
    if payload.len() < LEAF_HEADER_LEN {
        return Err(error::invalid_page(id, "truncated leaf header"));
    }
    let nkeys = u16::from_le_bytes([payload[0], payload[1]]) as usize;
    let level = u16::from_le_bytes([payload[2], payload[3]]);
    if level != 0 {
        return Err(error::invalid_page(id, format!("leaf with level {level}")));
    }
    let slots_end = LEAF_HEADER_LEN + nkeys * SLOT_LEN;
    if payload.len() < slots_end {
        return Err(error::invalid_page(id, "truncated leaf header"));
    }
    let payload_fits_u32 = payload.len() <= u32::MAX as usize;
    spans.reserve(nkeys);
    let slot_bytes = &payload[LEAF_HEADER_LEN..slots_end];
    let mut prev: Option<&[u8]> = None;
    for (i, slot) in slot_bytes.chunks_exact(SLOT_LEN).enumerate() {
        let off = u16::from_le_bytes([slot[0], slot[1]]) as usize;
        if off < slots_end {
            return Err(cell_oob(id, i));
        }
        let cell = payload.get(off..).ok_or_else(|| cell_oob(id, i))?;
        if cell.len() < LEAF_CELL_OVERHEAD {
            return Err(cell_oob(id, i));
        }
        let key_len = u16::from_le_bytes([cell[0], cell[1]]) as usize;
        let vtag = cell[2];
        let vlen = u32::from_le_bytes([cell[3], cell[4], cell[5], cell[6]]);
        let key_end_rel = LEAF_CELL_OVERHEAD + key_len;
        let key = cell.get(LEAF_CELL_OVERHEAD..key_end_rel).ok_or_else(|| cell_oob(id, i))?;
        if vtag == VTAG_INLINE {
            let val_end_rel = key_end_rel.checked_add(vlen as usize).ok_or_else(|| cell_oob(id, i))?;
            if cell.len() < val_end_rel {
                return Err(cell_oob(id, i));
            }
        } else if vtag == VTAG_OVERFLOW {
            let val_end_rel = key_end_rel.checked_add(OVERFLOW_REF_LEN).ok_or_else(|| cell_oob(id, i))?;
            if cell.len() < val_end_rel {
                return Err(cell_oob(id, i));
            }
            let first = u64::from_le_bytes([
                cell[key_end_rel],
                cell[key_end_rel + 1],
                cell[key_end_rel + 2],
                cell[key_end_rel + 3],
                cell[key_end_rel + 4],
                cell[key_end_rel + 5],
                cell[key_end_rel + 6],
                cell[key_end_rel + 7],
            ]);
            if first == 0 {
                return Err(error::invalid_page(id, format!("cell {i} has null overflow pointer")));
            }
        } else {
            return Err(error::invalid_page(id, format!("cell {i} has unknown value tag {vtag}")));
        }
        if let Some(p) = prev
            && key <= p
        {
            return Err(error::invalid_page(id, format!("keys out of order at cell {i}")));
        }
        prev = Some(key);
        let key_start = off + LEAF_CELL_OVERHEAD;
        let val_start = off + key_end_rel;
        if payload_fits_u32 {
            spans.push(LeafSpan {
                key_start: key_start as u32,
                key_len: key_len as u32,
                vtag,
                val_start: val_start as u32,
                vlen,
            });
        } else {
            spans.push(LeafSpan {
                key_start: span_u32(key_start, id, i)?,
                key_len: key_len as u32,
                vtag,
                val_start: span_u32(val_start, id, i)?,
                vlen,
            });
        }
    }
    Ok(())
}

pub fn leaf_spans(id: PageId, payload: &[u8]) -> Result<Vec<LeafSpan>> {
    let mut spans = Vec::new();
    leaf_spans_into(id, payload, &mut spans)?;
    Ok(spans)
}

// CONTRACT
/// Parse + validate an internal payload. Returns `(level, first_child, spans)`. Errors as for
/// `leaf_spans` plus: level 0 ("internal node with level 0"), nkeys 0 ("internal node without
/// separators"), any child (incl. first) == 0 ("null child pointer at <i>").
/// Validate an internal node header and slot-array bounds, returning
/// `(level, first_child, nkeys, slots_end)`.
#[inline(always)]
pub(crate) fn internal_header(id: PageId, payload: &[u8]) -> Result<(u16, PageId, usize, usize)> {
    if payload.len() < INTERNAL_HEADER_LEN {
        return Err(error::invalid_page(id, "truncated internal header"));
    }
    let nkeys = u16::from_le_bytes([payload[0], payload[1]]) as usize;
    let level = u16::from_le_bytes([payload[2], payload[3]]);
    let first_child = u64::from_le_bytes([
        payload[4], payload[5], payload[6], payload[7], payload[8], payload[9], payload[10], payload[11],
    ]);
    if level == 0 {
        return Err(error::invalid_page(id, "internal node with level 0"));
    }
    if nkeys == 0 {
        return Err(error::invalid_page(id, "internal node without separators"));
    }
    if first_child == 0 {
        return Err(error::invalid_page(id, "null child pointer at 0"));
    }
    let slots_end = INTERNAL_HEADER_LEN + nkeys * SLOT_LEN;
    if payload.len() < slots_end {
        return Err(error::invalid_page(id, "truncated internal header"));
    }
    Ok((level, PageId(first_child), nkeys, slots_end))
}

/// Validate and decode a single internal cell `i` (`i < nkeys`), returning
/// `(child_id, child_byte_offset, separator_key)`.
#[inline(always)]
pub(crate) fn internal_cell_at<'a>(
    id: PageId,
    payload: &'a [u8],
    slots_end: usize,
    i: usize,
) -> Result<(PageId, usize, &'a [u8])> {
    let slot_at = INTERNAL_HEADER_LEN + i * SLOT_LEN;
    let off = u16::from_le_bytes([payload[slot_at], payload[slot_at + 1]]) as usize;
    if off < slots_end {
        return Err(cell_oob(id, i));
    }
    let cell = payload.get(off..).ok_or_else(|| cell_oob(id, i))?;
    if cell.len() < INTERNAL_CELL_OVERHEAD {
        return Err(cell_oob(id, i));
    }
    let key_len = u16::from_le_bytes([cell[0], cell[1]]) as usize;
    let child = u64::from_le_bytes([
        cell[2], cell[3], cell[4], cell[5], cell[6], cell[7], cell[8], cell[9],
    ]);
    if child == 0 {
        // Cell i carries child i + 1 (child 0 is the header's first child).
        return Err(error::invalid_page(id, format!("null child pointer at {}", i + 1)));
    }
    let key_end_rel = INTERNAL_CELL_OVERHEAD + key_len;
    let key = cell.get(INTERNAL_CELL_OVERHEAD..key_end_rel).ok_or_else(|| cell_oob(id, i))?;
    Ok((PageId(child), off + 2, key))
}

/// Result of direct O(log N) binary-search routing inside a validated internal node header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct InternalRoute {
    pub(crate) child_idx: usize,
    pub(crate) child: PageId,
    /// Byte offset of the 8-byte `PageId` (`4` for `child0`, else `slot[child_idx - 1] + 2`).
    pub(crate) child_off: usize,
}

/// Binary-search `slot[start_idx..nkeys]` directly for the child covering `key`, given the
/// lower-bound child `(child, child_off)` and optional separator `lo_key` already verified to
/// satisfy `lo_key <= key`. Validates every probed cell (slot bounds, cell bounds, null child
/// pointer, and strict ascending order among probed separators).
#[allow(clippy::too_many_arguments)]
pub(crate) fn internal_child_from<'a>(
    id: PageId,
    payload: &'a [u8],
    start_idx: usize,
    nkeys: usize,
    slots_end: usize,
    mut child: PageId,
    mut child_off: usize,
    mut lo_key: Option<&'a [u8]>,
    key: &[u8],
) -> Result<InternalRoute> {
    let mut lo = start_idx;
    let mut hi = nkeys;
    let mut hi_key: Option<&'a [u8]> = None;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let (cell_child, cell_child_off, mid_key) = internal_cell_at(id, payload, slots_end, mid)?;
        if mid_key <= key {
            if let Some(lk) = lo_key
                && mid_key <= lk
            {
                return Err(error::invalid_page(id, format!("keys out of order at cell {mid}")));
            }
            lo_key = Some(mid_key);
            child = cell_child;
            child_off = cell_child_off;
            lo = mid + 1;
        } else {
            if let Some(hk) = hi_key
                && mid_key >= hk
            {
                return Err(error::invalid_page(id, format!("keys out of order at cell {mid}")));
            }
            hi_key = Some(mid_key);
            hi = mid;
        }
    }
    Ok(InternalRoute { child_idx: lo, child, child_off })
}

/// Binary-search `slot[0..nkeys]` directly for the child covering `key` (number of separators
/// `<= key`), validating every probed cell (slot bounds, cell bounds, null child pointer, and
/// strict ascending order among probed separators).
pub(crate) fn internal_child_for_header(
    id: PageId,
    payload: &[u8],
    first_child: PageId,
    nkeys: usize,
    slots_end: usize,
    key: &[u8],
) -> Result<InternalRoute> {
    internal_child_from(id, payload, 0, nkeys, slots_end, first_child, 4, None, key)
}

/// Direct O(log N) binary-search routing on an internal node payload (header + probed cells).
#[cfg(test)]
pub(crate) fn internal_child_direct(id: PageId, payload: &[u8], key: &[u8]) -> Result<(u16, InternalRoute)> {
    let (level, first_child, nkeys, slots_end) = internal_header(id, payload)?;
    let route = internal_child_for_header(id, payload, first_child, nkeys, slots_end, key)?;
    Ok((level, route))
}

pub(crate) fn internal_spans_into(
    id: PageId,
    payload: &[u8],
    spans: &mut Vec<InternalSpan>,
) -> Result<(u16, PageId)> {
    spans.clear();
    if payload.len() < INTERNAL_HEADER_LEN {
        return Err(error::invalid_page(id, "truncated internal header"));
    }
    let nkeys = u16::from_le_bytes([payload[0], payload[1]]) as usize;
    let level = u16::from_le_bytes([payload[2], payload[3]]);
    let first_child = u64::from_le_bytes([
        payload[4], payload[5], payload[6], payload[7], payload[8], payload[9], payload[10], payload[11],
    ]);
    if level == 0 {
        return Err(error::invalid_page(id, "internal node with level 0"));
    }
    if nkeys == 0 {
        return Err(error::invalid_page(id, "internal node without separators"));
    }
    if first_child == 0 {
        return Err(error::invalid_page(id, "null child pointer at 0"));
    }
    let slots_end = INTERNAL_HEADER_LEN + nkeys * SLOT_LEN;
    if payload.len() < slots_end {
        return Err(error::invalid_page(id, "truncated internal header"));
    }
    let payload_fits_u32 = payload.len() <= u32::MAX as usize;
    spans.reserve(nkeys);
    let slot_bytes = &payload[INTERNAL_HEADER_LEN..slots_end];
    let mut prev: Option<&[u8]> = None;
    for (i, slot) in slot_bytes.chunks_exact(SLOT_LEN).enumerate() {
        let off = u16::from_le_bytes([slot[0], slot[1]]) as usize;
        if off < slots_end {
            return Err(cell_oob(id, i));
        }
        let cell = payload.get(off..).ok_or_else(|| cell_oob(id, i))?;
        if cell.len() < INTERNAL_CELL_OVERHEAD {
            return Err(cell_oob(id, i));
        }
        let key_len = u16::from_le_bytes([cell[0], cell[1]]) as usize;
        let child = u64::from_le_bytes([
            cell[2], cell[3], cell[4], cell[5], cell[6], cell[7], cell[8], cell[9],
        ]);
        if child == 0 {
            // Cell i carries child i + 1 (child 0 is the header's first child).
            return Err(error::invalid_page(id, format!("null child pointer at {}", i + 1)));
        }
        let key_end_rel = INTERNAL_CELL_OVERHEAD + key_len;
        let key = cell.get(INTERNAL_CELL_OVERHEAD..key_end_rel).ok_or_else(|| cell_oob(id, i))?;
        if let Some(p) = prev
            && key <= p
        {
            return Err(error::invalid_page(id, format!("keys out of order at cell {i}")));
        }
        prev = Some(key);
        let key_start = off + INTERNAL_CELL_OVERHEAD;
        spans.push(InternalSpan {
            key_start: if payload_fits_u32 { key_start as u32 } else { span_u32(key_start, id, i)? },
            key_len: key_len as u32,
            child: PageId(child),
        });
    }
    Ok((level, PageId(first_child)))
}

pub fn internal_spans(id: PageId, payload: &[u8]) -> Result<(u16, PageId, Vec<InternalSpan>)> {
    let mut spans = Vec::new();
    let (level, first_child) = internal_spans_into(id, payload, &mut spans)?;
    Ok((level, first_child, spans))
}

/// Copy `payload` with the 8-byte internal child pointer at `child_off` patched to `id`.
#[inline]
pub(crate) fn patch_internal_child_at(payload: &[u8], child_off: usize, id: PageId) -> Vec<u8> {
    let mut out = payload.to_vec();
    out[child_off..child_off + 8].copy_from_slice(&id.0.to_le_bytes());
    out
}

/// Copy `payload` with internal child pointer `i` patched to `id`, using pre-parsed `spans`.
#[cfg(test)]
pub(crate) fn patch_internal_child(payload: &[u8], spans: &[InternalSpan], i: usize, id: PageId) -> Vec<u8> {
    let at = match i {
        0 => 4,
        _ => spans[i - 1].key_start as usize - INTERNAL_CELL_OVERHEAD + 2,
    };
    patch_internal_child_at(payload, at, id)
}

/// Borrowed entry for zero-allocation packed leaf encoding.
#[derive(Clone, Copy)]
pub(crate) enum RawLeafItem<'a> {
    /// Inline `(key, value)` to encode with `VTAG_INLINE`.
    Inline(&'a [u8], &'a [u8]),
    /// Already-encoded contiguous cell bytes copied verbatim from a validated leaf payload.
    RawCell(&'a [u8]),
}

/// Encode a leaf payload directly from borrowed `RawLeafItem`s whose exact entry `count` and
/// encoded `total` byte length are already known. Output is byte-for-byte identical to
/// `LeafNode::encode`. Never panics on invalid lengths.
pub(crate) fn encode_raw_leaf<'a>(
    count: usize,
    total: usize,
    cap: usize,
    items: impl Iterator<Item = RawLeafItem<'a>>,
) -> Result<Vec<u8>> {
    if total > cap {
        return Err(PgError::internal(format!("leaf node overflow: {total} bytes exceeds capacity {cap}")));
    }
    if total > usize::from(u16::MAX) {
        return Err(PgError::internal(format!("leaf cell offset {total} exceeds u16")));
    }
    let nkeys = u16::try_from(count)
        .map_err(|_| PgError::internal(format!("leaf node has {count} entries, more than u16 allows")))?;
    let mut out = vec![0u8; total];
    out[0..2].copy_from_slice(&nkeys.to_le_bytes());
    // level bytes [2..4] are already 0.
    let mut slot_pos = LEAF_HEADER_LEN;
    let mut cell_pos = LEAF_HEADER_LEN + SLOT_LEN * count;
    let mut written = 0usize;
    for item in items {
        if written >= count {
            return Err(PgError::internal("raw leaf encoder received more items than declared"));
        }
        let off = u16::try_from(cell_pos)
            .map_err(|_| PgError::internal(format!("leaf cell offset {cell_pos} exceeds u16")))?;
        out[slot_pos..slot_pos + SLOT_LEN].copy_from_slice(&off.to_le_bytes());
        slot_pos += SLOT_LEN;
        match item {
            RawLeafItem::Inline(k, v) => {
                let klen = u16::try_from(k.len())
                    .map_err(|_| PgError::internal(format!("leaf key length {} exceeds u16", k.len())))?;
                let vlen = u32::try_from(v.len())
                    .map_err(|_| PgError::internal(format!("leaf value length {} exceeds u32", v.len())))?;
                let end = cell_pos
                    .checked_add(LEAF_CELL_OVERHEAD)
                    .and_then(|x| x.checked_add(k.len()))
                    .and_then(|x| x.checked_add(v.len()))
                    .ok_or_else(|| PgError::internal("leaf cell length overflow"))?;
                if end > total {
                    return Err(PgError::internal("raw leaf encoder exceeded declared total length"));
                }
                out[cell_pos..cell_pos + 2].copy_from_slice(&klen.to_le_bytes());
                out[cell_pos + 2] = VTAG_INLINE;
                out[cell_pos + 3..cell_pos + 7].copy_from_slice(&vlen.to_le_bytes());
                let k_start = cell_pos + LEAF_CELL_OVERHEAD;
                let v_start = k_start + k.len();
                out[k_start..v_start].copy_from_slice(k);
                out[v_start..end].copy_from_slice(v);
                cell_pos = end;
            }
            RawLeafItem::RawCell(bytes) => {
                let end = cell_pos
                    .checked_add(bytes.len())
                    .ok_or_else(|| PgError::internal("leaf raw cell length overflow"))?;
                if end > total {
                    return Err(PgError::internal("raw leaf encoder exceeded declared total length"));
                }
                out[cell_pos..end].copy_from_slice(bytes);
                cell_pos = end;
            }
        }
        written += 1;
    }
    if written != count || cell_pos != total {
        return Err(PgError::internal("raw leaf encoder length mismatch"));
    }
    Ok(out)
}

/// Encode a leaf payload directly from borrowed `(key, inline_value)` slices whose exact entry
/// `count` and encoded `total` byte length are already known.
pub(crate) fn encode_inline_leaf<'a>(
    count: usize,
    total: usize,
    cap: usize,
    items: impl Iterator<Item = (&'a [u8], &'a [u8])>,
) -> Result<Vec<u8>> {
    if total > cap {
        return Err(PgError::internal(format!("leaf node overflow: {total} bytes exceeds capacity {cap}")));
    }
    if total > usize::from(u16::MAX) {
        return Err(PgError::internal(format!("leaf cell offset {total} exceeds u16")));
    }
    let nkeys = u16::try_from(count)
        .map_err(|_| PgError::internal(format!("leaf node has {count} entries, more than u16 allows")))?;
    let mut out = vec![0u8; total];
    out[0..2].copy_from_slice(&nkeys.to_le_bytes());
    let mut slot_pos = LEAF_HEADER_LEN;
    let mut cell_pos = LEAF_HEADER_LEN + SLOT_LEN * count;
    let mut written = 0usize;
    for (k, v) in items {
        if written >= count {
            return Err(PgError::internal("inline leaf encoder received more items than declared"));
        }
        let off = u16::try_from(cell_pos)
            .map_err(|_| PgError::internal(format!("leaf cell offset {cell_pos} exceeds u16")))?;
        out[slot_pos..slot_pos + SLOT_LEN].copy_from_slice(&off.to_le_bytes());
        slot_pos += SLOT_LEN;
        let klen = u16::try_from(k.len())
            .map_err(|_| PgError::internal(format!("leaf key length {} exceeds u16", k.len())))?;
        let vlen = u32::try_from(v.len())
            .map_err(|_| PgError::internal(format!("leaf value length {} exceeds u32", v.len())))?;
        let end = cell_pos
            .checked_add(LEAF_CELL_OVERHEAD)
            .and_then(|x| x.checked_add(k.len()))
            .and_then(|x| x.checked_add(v.len()))
            .ok_or_else(|| PgError::internal("leaf cell length overflow"))?;
        if end > total {
            return Err(PgError::internal("inline leaf encoder exceeded declared total length"));
        }
        out[cell_pos..cell_pos + 2].copy_from_slice(&klen.to_le_bytes());
        out[cell_pos + 2] = VTAG_INLINE;
        out[cell_pos + 3..cell_pos + 7].copy_from_slice(&vlen.to_le_bytes());
        let k_start = cell_pos + LEAF_CELL_OVERHEAD;
        let v_start = k_start + k.len();
        out[k_start..v_start].copy_from_slice(k);
        out[v_start..end].copy_from_slice(v);
        cell_pos = end;
        written += 1;
    }
    if written != count || cell_pos != total {
        return Err(PgError::internal("inline leaf encoder length mismatch"));
    }
    Ok(out)
}

/// Apply sorted inline-only `ops` directly to a packed leaf payload without decoding unchanged
/// entries. Returns:
/// - `Some(None)` when `ops` makes no changes;
/// - `Some(Some(payload))` when the updated leaf fits in `[min_len, cap]` with no overflow pages;
/// - `None` to fall back to the full owned `apply_leaf` path (overflow, non-packed, split, empty,
///   or underflow).
pub(crate) fn leaf_apply_ops_raw(
    payload: &[u8],
    spans: &[LeafSpan],
    ops: &[(&[u8], Option<&[u8]>)],
    max_inline: usize,
    min_len: usize,
    cap: usize,
) -> Option<Option<Vec<u8>>> {
    let n = spans.len();
    let slots_end = LEAF_HEADER_LEN + n * SLOT_LEN;
    let mut ends = slots_end;
    let mut op_idx = 0usize;
    let mut changed = false;
    let mut new_count = 0usize;
    let mut new_cell_bytes = 0usize;

    // Pass 1: verify cells are packed contiguously in slot order, match against sorted `ops`,
    // and compute final entry count and encoded byte length with zero allocations.
    for s in spans {
        if s.key_start as usize != ends + LEAF_CELL_OVERHEAD {
            return None;
        }
        let cell_start = ends;
        let cell_end = s.val_start as usize
            + if s.vtag == VTAG_OVERFLOW { OVERFLOW_REF_LEN } else { s.vlen as usize };
        let key = span_key(payload, s);

        while op_idx < ops.len() && ops[op_idx].0 < key {
            let (op_k, op_v) = ops[op_idx];
            if let Some(val) = op_v {
                if val.len() > max_inline {
                    return None;
                }
                new_count += 1;
                new_cell_bytes += LEAF_CELL_OVERHEAD + op_k.len() + val.len();
                changed = true;
            }
            op_idx += 1;
        }

        if op_idx < ops.len() && ops[op_idx].0 == key {
            let (op_k, op_v) = ops[op_idx];
            op_idx += 1;
            match (s.vtag, op_v) {
                (VTAG_INLINE, Some(val)) if val.len() <= max_inline => {
                    let old_val = &payload[s.val_start as usize..s.val_start as usize + s.vlen as usize];
                    if old_val == val {
                        new_count += 1;
                        new_cell_bytes += cell_end - cell_start;
                    } else {
                        new_count += 1;
                        new_cell_bytes += LEAF_CELL_OVERHEAD + op_k.len() + val.len();
                        changed = true;
                    }
                }
                (VTAG_INLINE, None) => {
                    changed = true;
                }
                // Overflow replacement/deletion or new overflow value falls back.
                _ => return None,
            }
        } else {
            new_count += 1;
            new_cell_bytes += cell_end - cell_start;
        }
        ends = cell_end;
    }
    if ends != payload.len() {
        return None;
    }
    while op_idx < ops.len() {
        let (op_k, op_v) = ops[op_idx];
        if let Some(val) = op_v {
            if val.len() > max_inline {
                return None;
            }
            new_count += 1;
            new_cell_bytes += LEAF_CELL_OVERHEAD + op_k.len() + val.len();
            changed = true;
        }
        op_idx += 1;
    }

    if !changed {
        return Some(None);
    }
    if new_count == 0 || new_count > usize::from(u16::MAX) {
        return None;
    }
    let new_slots_end = LEAF_HEADER_LEN + new_count * SLOT_LEN;
    let total = new_slots_end + new_cell_bytes;
    if total > cap || total > usize::from(u16::MAX) || total < min_len {
        return None;
    }

    // Pass 2: copy contiguous runs of untouched raw cells in single memcpys and emit only changed
    // inline cells into one exact allocation.
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&(new_count as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.resize(new_slots_end, 0);

    let mut out_slot = 0usize;
    let mut op_idx = 0usize;
    let mut run_start: Option<usize> = None;
    let mut run_end: usize = 0;

    let flush_run = |out: &mut Vec<u8>, run_start: &mut Option<usize>, run_end: usize| {
        if let Some(rs) = run_start.take() {
            out.extend_from_slice(&payload[rs..run_end]);
        }
    };
    let write_slot = |out: &mut Vec<u8>, slot_idx: &mut usize, off: usize| {
        let slot_at = LEAF_HEADER_LEN + *slot_idx * SLOT_LEN;
        out[slot_at..slot_at + SLOT_LEN].copy_from_slice(&(off as u16).to_le_bytes());
        *slot_idx += 1;
    };
    let write_inline = |out: &mut Vec<u8>, slot_idx: &mut usize, k: &[u8], v: &[u8]| {
        let off = out.len();
        write_slot(out, slot_idx, off);
        out.extend_from_slice(&(k.len() as u16).to_le_bytes());
        out.push(VTAG_INLINE);
        out.extend_from_slice(&(v.len() as u32).to_le_bytes());
        out.extend_from_slice(k);
        out.extend_from_slice(v);
    };
    // Current logical write cursor in `out` (accounting for an un-flushed untouched run).
    let mut out_cursor = new_slots_end;

    for s in spans {
        let cell_start = s.key_start as usize - LEAF_CELL_OVERHEAD;
        let cell_end = s.val_start as usize
            + if s.vtag == VTAG_OVERFLOW { OVERFLOW_REF_LEN } else { s.vlen as usize };
        let key = span_key(payload, s);

        while op_idx < ops.len() && ops[op_idx].0 < key {
            let (op_k, op_v) = ops[op_idx];
            if let Some(val) = op_v {
                flush_run(&mut out, &mut run_start, run_end);
                write_inline(&mut out, &mut out_slot, op_k, val);
                out_cursor = out.len();
            }
            op_idx += 1;
        }
        if op_idx < ops.len() && ops[op_idx].0 == key {
            let (op_k, op_v) = ops[op_idx];
            op_idx += 1;
            if let Some(val) = op_v {
                let old_val = &payload[s.val_start as usize..s.val_start as usize + s.vlen as usize];
                if old_val == val {
                    write_slot(&mut out, &mut out_slot, out_cursor);
                    if run_start.is_none() {
                        run_start = Some(cell_start);
                    }
                    run_end = cell_end;
                    out_cursor += cell_end - cell_start;
                } else {
                    flush_run(&mut out, &mut run_start, run_end);
                    write_inline(&mut out, &mut out_slot, op_k, val);
                    out_cursor = out.len();
                }
            } else {
                flush_run(&mut out, &mut run_start, run_end);
                out_cursor = out.len();
            }
        } else {
            write_slot(&mut out, &mut out_slot, out_cursor);
            if run_start.is_none() {
                run_start = Some(cell_start);
            }
            run_end = cell_end;
            out_cursor += cell_end - cell_start;
        }
    }
    flush_run(&mut out, &mut run_start, run_end);
    while op_idx < ops.len() {
        let (op_k, op_v) = ops[op_idx];
        if let Some(val) = op_v {
            write_inline(&mut out, &mut out_slot, op_k, val);
        }
        op_idx += 1;
    }

    debug_assert_eq!(out_slot, new_count);
    debug_assert_eq!(out.len(), total);
    Some(Some(out))
}

fn cell_oob(id: PageId, i: usize) -> PgError {
    error::invalid_page(id, format!("cell {i} out of bounds"))
}

/// Span offsets are stored as u32; a payload offset that does not fit is reported as corruption.
fn span_u32(v: usize, id: PageId, i: usize) -> Result<u32> {
    u32::try_from(v).map_err(|_| cell_oob(id, i))
}

/// A leaf payload with cell `i` removed (`replace`) and/or `add` put at position `i`, copied from
/// the old bytes without decoding the entries. `spans` are those of `payload`. `None` when the
/// cells do not lie one after another in slot order (as `LeafNode::encode` writes them) or the
/// result does not fit; the caller then goes through the owned node.
pub(crate) fn leaf_splice(
    payload: &[u8],
    spans: &[LeafSpan],
    i: usize,
    replace: bool,
    add: Option<(&[u8], &LeafValue)>,
    cap: usize,
) -> Option<Vec<u8>> {
    // Fast path for same-size inline replacement: clone the payload once and overwrite only the
    // value bytes without checking/shifting slots or re-encoding cells.
    if replace
        && let Some((key, LeafValue::Inline(v))) = add
        && let Some(s) = spans.get(i)
        && s.vtag == VTAG_INLINE
        && s.vlen as usize == v.len()
        && s.key_len as usize == key.len()
        && span_key(payload, s) == key
    {
        let start = s.val_start as usize;
        let end = start + v.len();
        if end <= payload.len() && payload.len() <= cap {
            let mut out = payload.to_vec();
            out[start..end].copy_from_slice(v);
            return Some(out);
        }
    }
    let n = spans.len();
    let slots_end = LEAF_HEADER_LEN + n * SLOT_LEN;
    let mut ends: usize = slots_end;
    // Start of cell `i` and of the first cell kept after it.
    let (mut cut, mut resume) = (None, None);
    for (at, s) in spans.iter().enumerate() {
        if s.key_start as usize != ends + LEAF_CELL_OVERHEAD {
            return None;
        }
        if at == i {
            cut = Some(ends);
        }
        if at == i + usize::from(replace) {
            resume = Some(ends);
        }
        ends = s.val_start as usize + if s.vtag == VTAG_OVERFLOW { OVERFLOW_REF_LEN } else { s.vlen as usize };
    }
    let cut = cut.unwrap_or(ends);
    let resume = resume.unwrap_or(ends);
    if i > n || (replace && i == n) || ends != payload.len() {
        return None;
    }
    let added = match add {
        None => 0,
        Some((key, value)) => LEAF_CELL_OVERHEAD + key.len() + value.stored_len(),
    };
    let count = n - usize::from(replace) + usize::from(add.is_some());
    let new_slots_end = LEAF_HEADER_LEN + count * SLOT_LEN;
    let total = new_slots_end + (cut - slots_end) + added + (ends - resume);
    if total > cap || total > usize::from(u16::MAX) {
        return None;
    }
    let mut out: Vec<u8> = Vec::with_capacity(total);
    out.extend_from_slice(&u16::try_from(count).ok()?.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    let slot = |at: usize, out: &mut Vec<u8>| -> Option<()> {
        out.extend_from_slice(&u16::try_from(at).ok()?.to_le_bytes());
        Some(())
    };
    let start = |at: usize| spans[at].key_start as usize - LEAF_CELL_OVERHEAD;
    for at in 0..i {
        slot(start(at) - slots_end + new_slots_end, &mut out)?;
    }
    let new_cut = new_slots_end + (cut - slots_end);
    if add.is_some() {
        slot(new_cut, &mut out)?;
    }
    for at in i + usize::from(replace)..n {
        slot(start(at) - resume + new_cut + added, &mut out)?;
    }
    out.extend_from_slice(&payload[slots_end..cut]);
    if let Some((key, value)) = add {
        out.extend_from_slice(&u16::try_from(key.len()).ok()?.to_le_bytes());
        match value {
            LeafValue::Inline(v) => {
                out.push(VTAG_INLINE);
                out.extend_from_slice(&u32::try_from(v.len()).ok()?.to_le_bytes());
                out.extend_from_slice(key);
                out.extend_from_slice(v);
            }
            LeafValue::Overflow { first, len } => {
                if first.is_none() {
                    return None;
                }
                out.push(VTAG_OVERFLOW);
                out.extend_from_slice(&len.to_le_bytes());
                out.extend_from_slice(key);
                out.extend_from_slice(&first.0.to_le_bytes());
            }
        }
    }
    out.extend_from_slice(&payload[resume..]);
    debug_assert_eq!(out.len(), total);
    Some(out)
}

// CONTRACT
/// Borrowed value reference from a leaf view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeafValueRef<'a> {
    Inline(&'a [u8]),
    Overflow { first: PageId, len: u32 },
}

// CONTRACT
/// Zero-copy validated view over a leaf payload (read path).
#[derive(Clone, Debug)]
pub struct LeafView<'a> {
    payload: &'a [u8],
    spans: Vec<LeafSpan>,
}

impl<'a> LeafView<'a> {
    pub fn parse(id: PageId, payload: &'a [u8]) -> Result<LeafView<'a>> {
        Ok(LeafView { payload, spans: leaf_spans(id, payload)? })
    }
    /// Build from spans previously produced by `leaf_spans` on the same payload.
    pub fn from_spans(payload: &'a [u8], spans: Vec<LeafSpan>) -> LeafView<'a> {
        LeafView { payload, spans }
    }
    pub fn len(&self) -> usize {
        self.spans.len()
    }
    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }
    pub fn spans(&self) -> &[LeafSpan] {
        &self.spans
    }
    pub fn key(&self, i: usize) -> &'a [u8] {
        span_key(self.payload, &self.spans[i])
    }
    pub fn value(&self, i: usize) -> LeafValueRef<'a> {
        span_value(self.payload, &self.spans[i])
    }
    pub fn search(&self, key: &[u8]) -> std::result::Result<usize, usize> {
        self.spans.binary_search_by(|s| span_key(self.payload, s).cmp(key))
    }
    pub fn to_owned_node(&self) -> LeafNode {
        LeafNode {
            entries: (0..self.len())
                .map(|i| LeafEntry {
                    key: self.key(i).to_vec(),
                    value: match self.value(i) {
                        LeafValueRef::Inline(v) => LeafValue::Inline(v.to_vec()),
                        LeafValueRef::Overflow { first, len } => LeafValue::Overflow { first, len },
                    },
                })
                .collect(),
        }
    }
}

/// Key bytes of a validated leaf span.
pub fn span_key<'a>(payload: &'a [u8], s: &LeafSpan) -> &'a [u8] {
    &payload[s.key_start as usize..(s.key_start + s.key_len) as usize]
}

/// Value of a validated leaf span.
pub fn span_value<'a>(payload: &'a [u8], s: &LeafSpan) -> LeafValueRef<'a> {
    let start = s.val_start as usize;
    if s.vtag == VTAG_OVERFLOW {
        let mut b = [0u8; 8];
        b.copy_from_slice(&payload[start..start + 8]);
        LeafValueRef::Overflow { first: PageId(u64::from_le_bytes(b)), len: s.vlen }
    } else {
        LeafValueRef::Inline(&payload[start..start + s.vlen as usize])
    }
}

/// Key bytes of a validated internal span.
pub fn internal_span_key<'a>(payload: &'a [u8], s: &InternalSpan) -> &'a [u8] {
    &payload[s.key_start as usize..(s.key_start + s.key_len) as usize]
}

// CONTRACT
/// Zero-copy validated view over an internal payload.
#[derive(Clone, Debug)]
pub struct InternalView<'a> {
    payload: &'a [u8],
    level: u16,
    first_child: PageId,
    spans: Vec<InternalSpan>,
}

impl<'a> InternalView<'a> {
    pub fn parse(id: PageId, payload: &'a [u8]) -> Result<InternalView<'a>> {
        let (level, first_child, spans) = internal_spans(id, payload)?;
        Ok(InternalView { payload, level, first_child, spans })
    }
    pub fn level(&self) -> u16 {
        self.level
    }
    /// Number of separator keys.
    pub fn len(&self) -> usize {
        self.spans.len()
    }
    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }
    pub fn num_children(&self) -> usize {
        self.spans.len() + 1
    }
    pub fn key(&self, i: usize) -> &'a [u8] {
        internal_span_key(self.payload, &self.spans[i])
    }
    pub fn child(&self, i: usize) -> PageId {
        if i == 0 { self.first_child } else { self.spans[i - 1].child }
    }
    /// Child index for `key` (number of separators `<= key`).
    pub fn child_index(&self, key: &[u8]) -> usize {
        self.spans.partition_point(|s| internal_span_key(self.payload, s) <= key)
    }
    pub fn children(&self) -> Vec<PageId> {
        (0..self.num_children()).map(|i| self.child(i)).collect()
    }
    /// The payload with child `i` pointing at `id`; nothing else changes.
    pub(crate) fn with_child(&self, i: usize, id: PageId) -> Vec<u8> {
        let mut out = self.payload.to_vec();
        // Child 0 is in the header; child `i` is in cell `i - 1`, before its key.
        let at = match i {
            0 => 4,
            _ => self.spans[i - 1].key_start as usize - INTERNAL_CELL_OVERHEAD + 2,
        };
        out[at..at + 8].copy_from_slice(&id.0.to_le_bytes());
        out
    }
    pub fn to_owned_node(&self) -> InternalNode {
        InternalNode {
            level: self.level,
            first_child: self.first_child,
            entries: (0..self.len()).map(|i| InternalEntry { key: self.key(i).to_vec(), child: self.child(i + 1) }).collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn splicing_a_leaf_equals_encoding_it() {
        let mut rng = Lcg(7);
        let mut node = LeafNode { entries: Vec::new() };
        let cap = node_capacity(PS);
        for round in 0..4000u64 {
            let payload = node.encode(PS).unwrap();
            let view = LeafView::parse(PageId(1), &payload).unwrap();
            let len = rng.below(4) as usize + 1;
            let key = rng.bytes(len);
            let value = if rng.below(8) == 0 {
                LeafValue::Overflow { first: PageId(round + 1), len: 9000 }
            } else {
                let len = rng.below(60) as usize;
                LeafValue::Inline(rng.bytes(len))
            };
            let full = node.entries.len() > 40;
            let (i, replace, add) = match view.search(&key) {
                Ok(i) => (i, true, (!full).then_some((key.as_slice(), &value))),
                Err(i) if full => (i.min(node.entries.len() - 1), true, None),
                Err(i) => (i, false, Some((key.as_slice(), &value))),
            };
            let spliced = leaf_splice(&payload, view.spans(), i, replace, add, cap).unwrap();
            if replace {
                node.entries.remove(i);
            }
            if let Some((k, v)) = add {
                node.entries.insert(i, entry(k, v.clone()));
            }
            assert_eq!(spliced, node.encode(PS).unwrap(), "round {round}");
        }
    }

    #[test]
    fn leaf_apply_ops_raw_matches_owned_encode() {
        let mut rng = Lcg(0x10A_BEEF_9999);
        let max_inline = max_inline_value(PS);
        let cap = node_capacity(PS);
        let mut node = LeafNode {
            entries: (0..20u32)
                .map(|i| entry(&format!("k{:03}", i * 3).into_bytes(), LeafValue::Inline(vec![i as u8; 10])))
                .collect(),
        };
        // Include an untouched overflow value to prove raw copies preserve it.
        node.entries.push(entry(b"zzz_ovf", LeafValue::Overflow { first: PageId(42), len: 9000 }));
        let payload = node.encode(PS).unwrap();
        let spans = leaf_spans(PageId(1), &payload).unwrap();

        // No-op (absent delete + equal inline put).
        let same_val = [0u8; 10];
        let noop_ops: Vec<(&[u8], Option<&[u8]>)> = vec![(b"k000", Some(&same_val)), (b"k001", None)];
        assert_eq!(leaf_apply_ops_raw(&payload, &spans, &noop_ops, max_inline, 0, cap), Some(None));

        // Mixed inserts, updates, deletes (head, middle, tail).
        for round in 0..50u64 {
            let mut ops_owned: Vec<(Vec<u8>, Option<Vec<u8>>)> = vec![
                (b"a000".to_vec(), Some(rng.bytes(8))),
                (b"k000".to_vec(), None),
                (b"k003".to_vec(), Some(rng.bytes(16))),
                (b"k014".to_vec(), Some(rng.bytes(4))),
                (b"k021".to_vec(), None),
                (b"k057".to_vec(), Some(vec![round as u8; 20])),
                (b"m999".to_vec(), Some(b"tail".to_vec())),
            ];
            ops_owned.sort_by(|a, b| a.0.cmp(&b.0));
            let ops_ref: Vec<(&[u8], Option<&[u8]>)> =
                ops_owned.iter().map(|(k, v)| (k.as_slice(), v.as_deref())).collect();
            let got = leaf_apply_ops_raw(&payload, &spans, &ops_ref, max_inline, 0, cap)
                .expect("should take fast raw path")
                .expect("should modify leaf");

            let mut expected = node.clone();
            for (k, v) in &ops_owned {
                match (expected.search(k), v) {
                    (Ok(i), Some(val)) => expected.entries[i].value = LeafValue::Inline(val.clone()),
                    (Ok(i), None) => {
                        expected.entries.remove(i);
                    }
                    (Err(i), Some(val)) => {
                        expected.entries.insert(i, entry(k, LeafValue::Inline(val.clone())));
                    }
                    (Err(_), None) => {}
                }
            }
            assert_eq!(got, expected.encode(PS).unwrap(), "round {round}");
        }

        // Overflow touch falls back.
        let ovf_touch: Vec<(&[u8], Option<&[u8]>)> = vec![(b"zzz_ovf", None)];
        assert_eq!(leaf_apply_ops_raw(&payload, &spans, &ovf_touch, max_inline, 0, cap), None);
        // Underflow falls back when min_len is above resulting length.
        let del_ops: Vec<(&[u8], Option<&[u8]>)> = vec![(b"k000", None)];
        assert_eq!(leaf_apply_ops_raw(&payload, &spans, &del_ops, max_inline, cap, cap), None);
    }

    #[test]
    fn size_rules_hold() {
        for ps in [4096u32, 8192, 16384, 32768, 65536] {
            let cap = node_capacity(ps);
            let max_leaf_cell = SLOT_LEN + LEAF_CELL_OVERHEAD + max_key_len(ps) + max_inline_value(ps);
            assert!(2 * max_leaf_cell + LEAF_HEADER_LEN <= cap, "ps {ps}");
            let max_int_cell = SLOT_LEN + INTERNAL_CELL_OVERHEAD + max_key_len(ps);
            assert!(3 * max_int_cell + INTERNAL_HEADER_LEN <= cap, "ps {ps}");
        }
        assert_eq!(max_key_len(8192), 1984);
    }

    const PS: u32 = 8192;

    /// Small deterministic generator for the fuzz-style tests (no external RNG).
    struct Lcg(u64);
    impl Lcg {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            self.0 >> 33
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next_u64() % n
        }
        fn bytes(&mut self, len: usize) -> Vec<u8> {
            (0..len).map(|_| self.next_u64() as u8).collect()
        }
    }

    fn entry(key: &[u8], value: LeafValue) -> LeafEntry {
        LeafEntry { key: key.to_vec(), value }
    }

    #[test]
    fn empty_leaf_roundtrip() {
        let node = LeafNode::default();
        let payload = node.encode(PS).unwrap();
        assert_eq!(payload, vec![0, 0, 0, 0]);
        assert_eq!(payload.len(), node.encoded_len());
        assert_eq!(LeafNode::decode(PageId(1), &payload).unwrap(), node);
    }

    #[test]
    fn mixed_leaf_roundtrip_and_length() {
        let node = LeafNode {
            entries: vec![
                entry(b"a", LeafValue::Inline(vec![1, 2, 3])),
                entry(b"bb", LeafValue::Overflow { first: PageId(9), len: 100_000 }),
                entry(b"ccc", LeafValue::Inline(Vec::new())),
            ],
        };
        let payload = node.encode(PS).unwrap();
        // 4 + (2+7+1+3) + (2+7+2+8) + (2+7+3+0)
        assert_eq!(node.encoded_len(), 48);
        assert_eq!(payload.len(), 48);
        assert_eq!(LeafNode::decode(PageId(1), &payload).unwrap(), node);
        let spans = leaf_spans(PageId(1), &payload).unwrap();
        assert_eq!(spans.len(), 3);
        assert_eq!(span_key(&payload, &spans[1]), b"bb");
        assert_eq!(span_value(&payload, &spans[1]), LeafValueRef::Overflow { first: PageId(9), len: 100_000 });
        assert_eq!(span_value(&payload, &spans[2]), LeafValueRef::Inline(&[]));
    }

    #[test]
    fn documented_leaf_example() {
        let payload: Vec<u8> = vec![1, 0, 0, 0, 6, 0, 1, 0, 0, 1, 0, 0, 0, b'k', b'v'];
        let spans = leaf_spans(PageId(1), &payload).unwrap();
        assert_eq!(
            spans,
            vec![LeafSpan { key_start: 13, key_len: 1, vtag: VTAG_INLINE, val_start: 14, vlen: 1 }]
        );
        let node = LeafNode::decode(PageId(1), &payload).unwrap();
        assert_eq!(node.entries, vec![entry(b"k", LeafValue::Inline(b"v".to_vec()))]);
        assert_eq!(node.encode(PS).unwrap(), payload);
    }

    #[test]
    fn max_size_leaf_cells_fit_two_per_node() {
        let k1 = vec![0u8; max_key_len(PS)];
        let k2 = vec![1u8; max_key_len(PS)];
        let node = LeafNode {
            entries: vec![
                entry(&k1, LeafValue::Inline(vec![7u8; max_inline_value(PS)])),
                entry(&k2, LeafValue::Inline(vec![8u8; max_inline_value(PS)])),
            ],
        };
        let payload = node.encode(PS).unwrap();
        assert_eq!(payload.len(), node.encoded_len());
        assert_eq!(LeafNode::decode(PageId(3), &payload).unwrap(), node);
    }

    #[test]
    fn leaf_overflow_is_internal_error() {
        let k = |b: u8| vec![b; max_key_len(PS)];
        let node = LeafNode {
            entries: vec![
                entry(&k(0), LeafValue::Inline(vec![0u8; max_inline_value(PS)])),
                entry(&k(1), LeafValue::Inline(vec![0u8; max_inline_value(PS)])),
                entry(&k(2), LeafValue::Inline(vec![0u8; max_inline_value(PS)])),
            ],
        };
        let err = node.encode(PS).unwrap_err();
        assert_eq!(err.sqlstate, pgarbor_common::SqlState::INTERNAL_ERROR);
        assert!(err.message.starts_with("leaf node overflow: "), "{}", err.message);
    }

    #[test]
    fn leaf_encode_rejects_unordered_keys() {
        let node = LeafNode {
            entries: vec![entry(b"b", LeafValue::Inline(vec![])), entry(b"a", LeafValue::Inline(vec![]))],
        };
        assert!(node.encode(PS).is_err());
        let dup = LeafNode {
            entries: vec![entry(b"a", LeafValue::Inline(vec![])), entry(b"a", LeafValue::Inline(vec![]))],
        };
        assert!(dup.encode(PS).is_err());
    }

    #[test]
    fn leaf_encode_rejects_null_overflow_page() {
        let node = LeafNode { entries: vec![entry(b"a", LeafValue::Overflow { first: PageId::NONE, len: 9 })] };
        assert!(node.encode(PS).is_err());
    }

    #[test]
    fn leaf_parse_reports_reasons() {
        let e = leaf_spans(PageId(1), &[]).unwrap_err();
        assert_eq!(e.sqlstate, pgarbor_common::SqlState::DATA_CORRUPTED);
        assert_eq!(e.detail.as_deref(), Some("truncated leaf header"));

        let e = leaf_spans(PageId(1), &[0, 0, 1, 0]).unwrap_err();
        assert_eq!(e.detail.as_deref(), Some("leaf with level 1"));

        // one slot pointing into the header
        let e = leaf_spans(PageId(1), &[1, 0, 0, 0, 2, 0]).unwrap_err();
        assert_eq!(e.detail.as_deref(), Some("cell 0 out of bounds"));

        // unknown value tag 7
        let e = leaf_spans(PageId(1), &[1, 0, 0, 0, 6, 0, 1, 0, 7, 0, 0, 0, 0, b'k']).unwrap_err();
        assert_eq!(e.detail.as_deref(), Some("cell 0 has unknown value tag 7"));

        // overflow cell with a zero first page
        let mut p = vec![1, 0, 0, 0, 6, 0, 1, 0, 1, 1, 0, 0, 0, b'k'];
        p.extend_from_slice(&[0u8; 8]);
        let e = leaf_spans(PageId(1), &p).unwrap_err();
        assert_eq!(e.detail.as_deref(), Some("cell 0 has null overflow pointer"));

        // keys out of order: "b" then "a"
        let p = vec![
            2, 0, 0, 0, // nkeys 2, level 0
            8, 0, 16, 0, // slots
            1, 0, 0, 0, 0, 0, 0, b'b', // cell 0: key "b", inline empty value
            1, 0, 0, 0, 0, 0, 0, b'a', // cell 1: key "a", inline empty value
        ];
        let e = leaf_spans(PageId(1), &p).unwrap_err();
        assert_eq!(e.detail.as_deref(), Some("keys out of order at cell 1"));
    }

    fn sample_internal() -> InternalNode {
        InternalNode {
            level: 1,
            first_child: PageId(2),
            entries: vec![
                InternalEntry { key: b"m".to_vec(), child: PageId(3) },
                InternalEntry { key: b"t".to_vec(), child: PageId(4) },
            ],
        }
    }

    #[test]
    fn internal_roundtrip() {
        let node = sample_internal();
        let payload = node.encode(PS).unwrap();
        // 12 + 2 * (2 + 10 + 1)
        assert_eq!(payload.len(), 38);
        assert_eq!(payload.len(), node.encoded_len());
        assert_eq!(InternalNode::decode(PageId(5), &payload).unwrap(), node);
        let (level, first, spans) = internal_spans(PageId(5), &payload).unwrap();
        assert_eq!((level, first, spans.len()), (1, PageId(2), 2));
        assert_eq!(internal_span_key(&payload, &spans[1]), b"t");
        assert_eq!(spans[1].child, PageId(4));
    }

    #[test]
    fn internal_single_separator_roundtrip() {
        let node = InternalNode {
            level: 3,
            first_child: PageId(1),
            entries: vec![InternalEntry { key: Vec::new(), child: PageId(2) }],
        };
        let payload = node.encode(PS).unwrap();
        assert_eq!(payload.len(), node.encoded_len());
        assert_eq!(InternalNode::decode(PageId(1), &payload).unwrap(), node);
    }

    #[test]
    fn internal_encode_rejects_invalid_input() {
        let mut n = sample_internal();
        n.entries.clear();
        assert!(n.encode(PS).is_err());

        let mut n = sample_internal();
        n.level = 0;
        assert!(n.encode(PS).is_err());

        let mut n = sample_internal();
        n.first_child = PageId::NONE;
        assert!(n.encode(PS).is_err());

        let mut n = sample_internal();
        n.entries[1].child = PageId::NONE;
        assert!(n.encode(PS).is_err());

        let mut n = sample_internal();
        n.entries[1].key = b"a".to_vec();
        assert!(n.encode(PS).is_err());
    }

    #[test]
    fn internal_parse_reports_reasons() {
        let e = internal_spans(PageId(1), &[1, 0, 0, 0]).unwrap_err();
        assert_eq!(e.detail.as_deref(), Some("truncated internal header"));
        let mut p = sample_internal().encode(PS).unwrap();
        p[2] = 0; // level 0
        let e = internal_spans(PageId(1), &p).unwrap_err();
        assert_eq!(e.detail.as_deref(), Some("internal node with level 0"));
        let mut p = sample_internal().encode(PS).unwrap();
        p[0] = 0;
        p[1] = 0;
        let e = internal_spans(PageId(1), &p).unwrap_err();
        assert_eq!(e.detail.as_deref(), Some("internal node without separators"));
        let mut p = sample_internal().encode(PS).unwrap();
        p[4..12].copy_from_slice(&[0u8; 8]);
        let e = internal_spans(PageId(1), &p).unwrap_err();
        assert_eq!(e.detail.as_deref(), Some("null child pointer at 0"));
        let mut p = sample_internal().encode(PS).unwrap();
        // second cell's child becomes null: cell 1 carries child index 2
        let off = u16::from_le_bytes([p[14], p[15]]) as usize;
        p[off + 2..off + 10].copy_from_slice(&[0u8; 8]);
        let e = internal_spans(PageId(1), &p).unwrap_err();
        assert_eq!(e.detail.as_deref(), Some("null child pointer at 2"));
    }

    #[test]
    fn random_payloads_never_panic() {
        let mut rng = Lcg(0x5EED_1234_ABCD_0001);
        for _ in 0..20_000 {
            let len = rng.below(300) as usize;
            let mut p = rng.bytes(len);
            // Bias the header so the slot/cell paths are exercised, not just the truncation check.
            if len >= 12 && rng.below(2) == 0 {
                p[0] = rng.below(8) as u8;
                p[1] = 0;
                p[2] = rng.below(3) as u8;
                p[3] = 0;
            }
            let _ = leaf_spans(PageId(1), &p);
            let _ = internal_spans(PageId(1), &p);
            let _ = LeafNode::decode(PageId(1), &p);
            let _ = InternalNode::decode(PageId(1), &p);
        }
    }

    #[test]
    fn mutated_valid_payloads_never_panic() {
        let mut rng = Lcg(0xFEED_BEEF_0042_0007);
        let leaf = LeafNode {
            entries: vec![
                entry(b"alpha", LeafValue::Inline(vec![1, 2, 3, 4])),
                entry(b"beta", LeafValue::Overflow { first: PageId(5), len: 70_000 }),
                entry(b"gamma", LeafValue::Inline(vec![9; 20])),
            ],
        }
        .encode(PS)
        .unwrap();
        let internal = sample_internal().encode(PS).unwrap();
        for base in [&leaf, &internal] {
            for _ in 0..10_000 {
                let mut p = base.clone();
                let flips = 1 + rng.below(4) as usize;
                for _ in 0..flips {
                    let at = rng.below(p.len() as u64) as usize;
                    p[at] = rng.next_u64() as u8;
                }
                let cut = rng.below(p.len() as u64 + 1) as usize;
                p.truncate(cut);
                let _ = leaf_spans(PageId(1), &p);
                let _ = internal_spans(PageId(1), &p);
                let _ = leaf_get_direct(PageId(1), &p, b"beta");
                let _ = internal_child_direct(PageId(1), &p, b"m");
            }
        }
    }

    #[test]
    fn leaf_get_direct_and_internal_child_direct_match_spans() {
        let mut leaf = LeafNode::default();
        for i in 0..80u32 {
            let k = format!("key-{i:03}").into_bytes();
            let v = if i == 42 {
                LeafValue::Overflow { first: PageId(99), len: 12_345 }
            } else {
                LeafValue::Inline(format!("val-{i:03}").into_bytes())
            };
            leaf.entries.push(entry(&k, v));
        }
        let lp = leaf.encode(PS).unwrap();
        for i in 0..80u32 {
            let k = format!("key-{i:03}").into_bytes();
            let got = leaf_get_direct(PageId(10), &lp, &k).unwrap();
            if i == 42 {
                assert_eq!(got, Some(LeafValueRef::Overflow { first: PageId(99), len: 12_345 }));
            } else {
                let ev = format!("val-{i:03}").into_bytes();
                assert_eq!(got, Some(LeafValueRef::Inline(ev.as_slice())));
            }
        }
        for miss in [&b""[..], b"key-", b"key-000a", b"key-079a", b"zzz"] {
            assert_eq!(leaf_get_direct(PageId(10), &lp, miss).unwrap(), None);
        }

        // Empty leaf accepted (matches leaf_spans).
        let empty = LeafNode::default().encode(PS).unwrap();
        assert_eq!(leaf_get_direct(PageId(10), &empty, b"a").unwrap(), None);

        // Corruption checks on header and probed cells.
        assert_eq!(
            leaf_get_direct(PageId(10), &[], b"a").unwrap_err().detail.as_deref(),
            Some("truncated leaf header")
        );
        assert_eq!(
            leaf_get_direct(PageId(10), &[0, 0, 2, 0], b"a").unwrap_err().detail.as_deref(),
            Some("leaf with level 2")
        );
        assert_eq!(
            leaf_get_direct(PageId(10), &[1, 0, 0, 0, 2, 0], b"a").unwrap_err().detail.as_deref(),
            Some("cell 0 out of bounds")
        );
        let mut null_ovf = vec![1, 0, 0, 0, 6, 0, 1, 0, 1, 1, 0, 0, 0, b'k'];
        null_ovf.extend_from_slice(&[0u8; 8]);
        assert_eq!(
            leaf_get_direct(PageId(10), &null_ovf, b"k").unwrap_err().detail.as_deref(),
            Some("cell 0 has null overflow pointer")
        );
        let bad_tag = vec![1, 0, 0, 0, 6, 0, 1, 0, 9, 0, 0, 0, 0, b'k'];
        assert_eq!(
            leaf_get_direct(PageId(10), &bad_tag, b"k").unwrap_err().detail.as_deref(),
            Some("cell 0 has unknown value tag 9")
        );
        // Probed ordering inversion across 3 cells: ["c", "b", "a"], searching "d".
        let ooo = vec![
            3, 0, 0, 0,
            10, 0, 18, 0, 26, 0,
            1, 0, 0, 0, 0, 0, 0, b'c',
            1, 0, 0, 0, 0, 0, 0, b'b',
            1, 0, 0, 0, 0, 0, 0, b'a',
        ];
        let err = leaf_get_direct(PageId(10), &ooo, b"d").unwrap_err();
        assert_eq!(err.sqlstate, pgarbor_common::SqlState::DATA_CORRUPTED);
        assert_eq!(err.detail.as_deref(), Some("keys out of order at cell 2"));

        // Internal routing & patch_internal_child_at.
        let mut internal = InternalNode { level: 2, first_child: PageId(100), entries: Vec::new() };
        for i in 0..40u32 {
            internal.entries.push(InternalEntry {
                key: format!("s{:03}", i * 2 + 1).into_bytes(),
                child: PageId(101 + i as u64),
            });
        }
        let ip = internal.encode(PS).unwrap();
        let (_, _, spans) = internal_spans(PageId(20), &ip).unwrap();
        for i in 0..=81u32 {
            let k = format!("s{i:03}").into_bytes();
            let (lvl, route) = internal_child_direct(PageId(20), &ip, &k).unwrap();
            assert_eq!(lvl, 2);
            let want_idx = internal.child_index(&k);
            assert_eq!(route.child_idx, want_idx);
            assert_eq!(route.child, internal.child_at(want_idx));
            let patched_direct = patch_internal_child_at(&ip, route.child_off, PageId(9000 + i as u64));
            let patched_span = patch_internal_child(&ip, &spans, want_idx, PageId(9000 + i as u64));
            assert_eq!(patched_direct, patched_span);
            let (_, after) = internal_child_direct(PageId(20), &patched_direct, &k).unwrap();
            assert_eq!(after.child, PageId(9000 + i as u64));
        }

        // Internal header and probed-cell errors.
        assert_eq!(
            internal_child_direct(PageId(20), &[1, 0], b"a").unwrap_err().detail.as_deref(),
            Some("truncated internal header")
        );
        let mut bad_int = ip.clone();
        bad_int[2] = 0;
        assert_eq!(
            internal_child_direct(PageId(20), &bad_int, b"s000").unwrap_err().detail.as_deref(),
            Some("internal node with level 0")
        );
        let mut null_c0 = ip.clone();
        null_c0[4..12].copy_from_slice(&0u64.to_le_bytes());
        assert_eq!(
            internal_child_direct(PageId(20), &null_c0, b"s000").unwrap_err().detail.as_deref(),
            Some("null child pointer at 0")
        );
        // Probe cell mid = 20 (child index 21) with null child pointer.
        let mut null_cmid = ip.clone();
        let off = u16::from_le_bytes([null_cmid[12 + 20 * 2], null_cmid[13 + 20 * 2]]) as usize;
        null_cmid[off + 2..off + 10].copy_from_slice(&0u64.to_le_bytes());
        assert_eq!(
            internal_child_direct(PageId(20), &null_cmid, b"s041").unwrap_err().detail.as_deref(),
            Some("null child pointer at 21")
        );
    }

    #[test]
    fn leaf_replace_same_size_inline_and_leaf_splice_match_encode() {
        let cap = node_capacity(PS);
        let max_inline = max_inline_value(PS);
        let mut node = LeafNode {
            entries: (0..25u32)
                .map(|i| entry(&format!("k{i:03}").into_bytes(), LeafValue::Inline(format!("v{i:03}-aaaa").into_bytes())))
                .collect(),
        };
        node.entries.push(entry(b"ovf", LeafValue::Overflow { first: PageId(7), len: 5000 }));
        let payload = node.encode(PS).unwrap();

        // Single-op no-op.
        assert_eq!(
            leaf_replace_same_size_inline(PageId(1), &payload, &[(b"k005", Some(b"v005-aaaa"))], max_inline, 0, cap)
                .unwrap(),
            LeafInPlaceOutcome::Unchanged
        );
        // Single-op same-size replace.
        let LeafInPlaceOutcome::Replaced(got) = leaf_replace_same_size_inline(
            PageId(1),
            &payload,
            &[(b"k005", Some(b"v005-ZZZZ"))],
            max_inline,
            0,
            cap,
        )
        .unwrap() else {
            panic!("expected Replaced");
        };
        let mut expected = node.clone();
        expected.entries[5].value = LeafValue::Inline(b"v005-ZZZZ".to_vec());
        assert_eq!(got, expected.encode(PS).unwrap());

        // Multi-op same-size replace (including one unchanged op).
        let ops: Vec<(&[u8], Option<&[u8]>)> = vec![
            (b"k000", Some(b"v000-1111")),
            (b"k005", Some(b"v005-aaaa")), // unchanged
            (b"k012", Some(b"v012-2222")),
            (b"k024", Some(b"v024-3333")),
        ];
        let LeafInPlaceOutcome::Replaced(got_multi) =
            leaf_replace_same_size_inline(PageId(1), &payload, &ops, max_inline, 0, cap).unwrap()
        else {
            panic!("expected Replaced for multi-op");
        };
        let mut expected_multi = node.clone();
        expected_multi.entries[0].value = LeafValue::Inline(b"v000-1111".to_vec());
        expected_multi.entries[12].value = LeafValue::Inline(b"v012-2222".to_vec());
        expected_multi.entries[24].value = LeafValue::Inline(b"v024-3333".to_vec());
        assert_eq!(got_multi, expected_multi.encode(PS).unwrap());

        // Fallbacks: insert, delete, length change, overflow, underflow, >16 ops.
        assert_eq!(
            leaf_replace_same_size_inline(PageId(1), &payload, &[(b"k999", Some(b"v999-aaaa"))], max_inline, 0, cap)
                .unwrap(),
            LeafInPlaceOutcome::Fallback
        );
        assert_eq!(
            leaf_replace_same_size_inline(PageId(1), &payload, &[(b"k005", None)], max_inline, 0, cap).unwrap(),
            LeafInPlaceOutcome::Fallback
        );
        assert_eq!(
            leaf_replace_same_size_inline(PageId(1), &payload, &[(b"k005", Some(b"short"))], max_inline, 0, cap)
                .unwrap(),
            LeafInPlaceOutcome::Fallback
        );
        assert_eq!(
            leaf_replace_same_size_inline(PageId(1), &payload, &[(b"ovf", Some(b"12345678"))], max_inline, 0, cap)
                .unwrap(),
            LeafInPlaceOutcome::Fallback
        );
        assert_eq!(
            leaf_replace_same_size_inline(PageId(1), &payload, &[(b"k005", Some(b"v005-ZZZZ"))], max_inline, cap, cap)
                .unwrap(),
            LeafInPlaceOutcome::Fallback
        );
        // Non-ascending ops fall back.
        assert_eq!(
            leaf_replace_same_size_inline(
                PageId(1),
                &payload,
                &[(b"k006", Some(b"v006-XXXX")), (b"k005", Some(b"v005-XXXX"))],
                max_inline,
                0,
                cap,
            )
            .unwrap(),
            LeafInPlaceOutcome::Fallback
        );
        // > MAX_INPLACE_LEAF_OPS falls back.
        let many: Vec<(Vec<u8>, Vec<u8>)> = (0..17u32)
            .map(|i| (format!("k{i:03}").into_bytes(), format!("v{i:03}-XXXX").into_bytes()))
            .collect();
        let many_ops: Vec<(&[u8], Option<&[u8]>)> = many.iter().map(|(k, v)| (k.as_slice(), Some(v.as_slice()))).collect();
        assert_eq!(
            leaf_replace_same_size_inline(PageId(1), &payload, &many_ops, max_inline, 0, cap).unwrap(),
            LeafInPlaceOutcome::Fallback
        );

        // `leaf_splice` same-size inline fast path matches full encode.
        let spans = leaf_spans(PageId(1), &payload).unwrap();
        let spliced = leaf_splice(&payload, &spans, 5, true, Some((b"k005", &LeafValue::Inline(b"v005-ZZZZ".to_vec()))), cap).unwrap();
        assert_eq!(spliced, expected.encode(PS).unwrap());
    }
}
