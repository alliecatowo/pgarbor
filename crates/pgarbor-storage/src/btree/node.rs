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
            self.first_child = id;
        } else {
            self.entries[i - 1].child = id;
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

#[path = "node_read.rs"]
mod node_read;
#[path = "node_write.rs"]
mod node_write;

pub use node_read::{internal_spans, leaf_spans};
pub(crate) use node_read::{
    internal_cell_at, internal_child_for_header, internal_child_from, internal_header,
    leaf_cell_at, leaf_get_direct, leaf_header, leaf_replace_same_size_inline,
    leaf_spans_into, patch_internal_child_at, InternalNodeSlice, InternalRoute,
    InternalSearchStart, LeafInPlaceOutcome,
};
#[cfg(test)]
pub(crate) use node_read::{internal_child_direct, patch_internal_child};
pub use node_write::{
    internal_span_key, span_key, span_value, InternalView, LeafValueRef, LeafView,
};
pub(crate) use node_write::{
    encode_inline_leaf, encode_raw_leaf, leaf_apply_ops_raw, leaf_splice, RawLeafItem,
};
use node_write::{cell_oob, span_u32};

#[cfg(test)]
#[path = "node_tests.rs"]
mod tests;
