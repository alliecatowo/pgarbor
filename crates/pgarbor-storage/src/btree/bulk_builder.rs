use super::*;

// CONTRACT
/// Build a new tree from strictly ascending `(key, value)` items; returns its root (`NONE` for no
/// items). Streaming, O(height) memory: keep one open node per level; when a node is closed
/// (fill rule above; always >= 1 entry, and a single entry that alone exceeds the fill target is
/// still placed), write it with `sink.write_new` and push `(first_key, id)` into the parent
/// level (first child of a parent becomes `first_child`, later ones become separators with that
/// child's first key). At the end close all levels bottom-up; a level with exactly one node is
/// the root. Before closing the last node of a level, if it is below `underflow_threshold` and a
/// previous sibling exists, rebalance the last two nodes of that level by bytes (requires keeping
/// the previous closed node unwritten until its successor closes — "write one behind").
/// Values longer than `max_inline_value` go through `write_overflow`.
///
/// Errors: keys not strictly ascending → `PgError::internal("bulk build input keys are not
/// strictly ascending")`; key too long → `error::key_too_large`; item `Err` propagates.
pub fn build_from_sorted(
    sink: &mut dyn PageSink,
    items: &mut dyn Iterator<Item = Result<(Vec<u8>, Vec<u8>)>>,
) -> Result<PageId> {
    let page_size = sink.page_size();
    let max_key = max_stored_key_len(page_size);
    let max_inline = max_inline_value(page_size);
    let mut builder = Builder::new(page_size);
    for item in items {
        let (key, value) = item?;
        if let Some(prev) = builder.last_leaf_key()
            && key.as_slice() <= prev
        {
            return Err(PgError::internal("bulk build input keys are not strictly ascending"));
        }
        if key.len() > max_key {
            return Err(error::key_too_large(key.len(), max_key));
        }
        if value.len() as u64 > u32::MAX as u64 {
            return Err(error::value_too_large(value.len(), u32::MAX as u64));
        }
        let stored = if value.len() > max_inline {
            let first = write_overflow(sink, &value)?;
            LeafValue::Overflow { first, len: value.len() as u32 }
        } else {
            LeafValue::Inline(value)
        };
        builder.push(sink, 0, Item::Leaf(LeafEntry { key, value: stored }))?;
    }
    builder.finish(sink)
}

// ---------------------------------------------------------------------------------------------
// Private bulk-build machinery.
// ---------------------------------------------------------------------------------------------

/// Node kind of one builder level: level 0 holds leaf entries, higher levels hold child pointers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Leaf,
    Internal,
}

fn kind_of(lvl: usize) -> Kind {
    if lvl == 0 { Kind::Leaf } else { Kind::Internal }
}

fn header_len(kind: Kind) -> usize {
    match kind {
        Kind::Leaf => LEAF_HEADER_LEN,
        Kind::Internal => INTERNAL_HEADER_LEN,
    }
}

/// One item of an open or closed node. `Child.key` is the first key of the child subtree, which
/// becomes the separator in the parent (and is also the first key of the child's node).
pub(super) enum Item {
    Leaf(LeafEntry),
    Child { key: Vec<u8>, id: PageId },
}

impl Item {
    fn key(&self) -> &[u8] {
        match self {
            Item::Leaf(e) => e.key.as_slice(),
            Item::Child { key, .. } => key.as_slice(),
        }
    }

    /// Cell plus slot bytes as they appear in the encoded node.
    fn encoded_len(&self) -> usize {
        match self {
            Item::Leaf(e) => e.encoded_len(),
            Item::Child { key, .. } => SLOT_LEN + INTERNAL_CELL_OVERHEAD + key.len(),
        }
    }
}

/// Bytes an item adds to its node. The first child of an internal node is the leftmost pointer,
/// which is already covered by the node header and costs nothing.
fn cost(kind: Kind, first: bool, item: &Item) -> usize {
    match kind {
        Kind::Internal if first => 0,
        _ => item.encoded_len(),
    }
}

/// Encode `items` as one node of level `lvl` and write it as a new page.
fn write_items(sink: &mut dyn PageSink, lvl: usize, items: Vec<Item>, page_size: u32) -> Result<PageId> {
    let node = match kind_of(lvl) {
        Kind::Leaf => {
            let mut entries = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Item::Leaf(e) => entries.push(e),
                    Item::Child { .. } => {
                        return Err(PgError::internal("bulk build leaf level holds child pointers"));
                    }
                }
            }
            Node::Leaf(LeafNode { entries })
        }
        Kind::Internal => {
            let level = u16::try_from(lvl)
                .map_err(|_| PgError::internal("bulk build exceeds maximum b-tree height"))?;
            let mut first_child = PageId::NONE;
            let mut entries = Vec::with_capacity(items.len().saturating_sub(1));
            for (i, item) in items.into_iter().enumerate() {
                match item {
                    Item::Child { key, id } => {
                        if i == 0 {
                            first_child = id;
                        } else {
                            entries.push(InternalEntry { key, child: id });
                        }
                    }
                    Item::Leaf(_) => {
                        return Err(PgError::internal("bulk build internal level holds leaf entries"));
                    }
                }
            }
            if first_child.is_none() {
                return Err(PgError::internal("bulk build closed an empty internal node"));
            }
            Node::Internal(InternalNode { level, first_child, entries })
        }
    };
    let (kind, payload) = encode_node(&node, page_size)?;
    sink.write_new(kind, payload)
}

/// Byte sizes of the two nodes produced by splitting `all` before index `s`. Internal nodes do not
/// pay for their first child (it lives in the header), so the right node's first item is free too.
fn split_sizes(kind: Kind, head: usize, prefix: &[usize], s: usize) -> (usize, usize) {
    let n = prefix.len() - 1;
    match kind {
        Kind::Leaf => (head + prefix[s], head + prefix[n] - prefix[s]),
        Kind::Internal => (head + prefix[s] - prefix[1], head + prefix[n] - prefix[s + 1]),
    }
}

/// Rebalance two adjacent nodes given as their concatenated items. Returns one node when everything
/// fits in a single node (the merge keeps the last node at least half full), otherwise two nodes
/// split at the byte-balanced boundary. Internal nodes keep at least two children each.
fn rebalance(kind: Kind, mut all: Vec<Item>, page_size: u32) -> Result<(Vec<Item>, Option<Vec<Item>>)> {
    let cap = node_capacity(page_size);
    let head = header_len(kind);
    let n = all.len();
    if n < 2 {
        return Ok((all, None));
    }
    let mut prefix = Vec::with_capacity(n + 1);
    prefix.push(0usize);
    for item in &all {
        let next = prefix[prefix.len() - 1] + item.encoded_len();
        prefix.push(next);
    }
    let merged = match kind {
        Kind::Leaf => head + prefix[n],
        Kind::Internal => head + prefix[n] - prefix[1],
    };
    if merged <= cap {
        return Ok((all, None));
    }
    let (lo, hi) = match kind {
        Kind::Leaf => (1, n - 1),
        Kind::Internal => (2, n.saturating_sub(2)),
    };
    let mut best: Option<(usize, usize)> = None;
    for s in lo..=hi {
        let (left, right) = split_sizes(kind, head, &prefix, s);
        let diff = left.abs_diff(right);
        if best.is_none_or(|(d, _)| diff < d) {
            best = Some((diff, s));
        }
    }
    let Some((_, s)) = best else {
        return Err(PgError::internal("bulk build could not balance adjacent nodes"));
    };
    let (left, right) = split_sizes(kind, head, &prefix, s);
    if left > cap || right > cap {
        return Err(PgError::internal("bulk build could not balance adjacent nodes"));
    }
    let right_items = all.split_off(s);
    Ok((all, Some(right_items)))
}

/// Open node and closed-but-unwritten node of one level.
struct Level {
    /// The node currently being filled.
    open: Vec<Item>,
    /// Encoded length of `open` (header included).
    open_bytes: usize,
    /// The most recently closed node. It is written only when its successor closes or at finish,
    /// so the last two nodes of a level can still be rebalanced.
    held: Option<Vec<Item>>,
}

pub(super) struct Builder {
    page_size: u32,
    /// Closing threshold for an open node, in encoded bytes.
    fill_limit: usize,
    /// A final node below this many bytes is rebalanced with its predecessor. This is half of
    /// `node_capacity`, which is the STO-10 acceptance floor (`underflow_threshold` is only a
    /// quarter of capacity, which would leave leaves between 25% and 50% full).
    min_fill: usize,
    levels: Vec<Level>,
}

impl Builder {
    pub(super) fn new(page_size: u32) -> Builder {
        let cap = node_capacity(page_size);
        Builder {
            page_size,
            fill_limit: cap * BULK_FILL_PERCENT / 100,
            min_fill: cap / 2,
            levels: Vec::new(),
        }
    }

    /// Return the most recently pushed leaf key without cloning.
    fn last_leaf_key(&self) -> Option<&[u8]> {
        let lv = self.levels.first()?;
        lv.open
            .last()
            .or_else(|| lv.held.as_deref().and_then(|h| h.last()))
            .map(Item::key)
    }

    /// Add `item` to level `lvl`, closing the open node first when the item would overflow the
    /// fill target. A closed node is written one behind, when its successor closes.
    pub(super) fn push(&mut self, sink: &mut dyn PageSink, lvl: usize, item: Item) -> Result<()> {
        while lvl >= self.levels.len() {
            self.levels.push(Level { open: Vec::new(), open_bytes: 0, held: None });
        }
        let kind = kind_of(lvl);
        let (has_open, open_bytes) = (!self.levels[lvl].open.is_empty(), self.levels[lvl].open_bytes);
        if has_open && open_bytes + cost(kind, false, &item) > self.fill_limit {
            let closed = std::mem::take(&mut self.levels[lvl].open);
            let older = self.levels[lvl].held.replace(closed);
            if let Some(items) = older {
                self.emit(sink, lvl, items)?;
            }
        }
        let lv = &mut self.levels[lvl];
        if lv.open.is_empty() {
            lv.open_bytes = header_len(kind);
        }
        lv.open_bytes += cost(kind, lv.open.is_empty(), &item);
        lv.open.push(item);
        Ok(())
    }

    /// Write a closed node of level `lvl` and register it with the parent level.
    fn emit(&mut self, sink: &mut dyn PageSink, lvl: usize, items: Vec<Item>) -> Result<()> {
        let first_key = match items.first() {
            Some(item) => item.key().to_vec(),
            None => return Err(PgError::internal("bulk build closed an empty node")),
        };
        let id = write_items(sink, lvl, items, self.page_size)?;
        self.push(sink, lvl + 1, Item::Child { key: first_key, id })
    }

    /// Close every level bottom-up and return the root. Levels that end up with a single node
    /// make that node the root.
    fn finish(&mut self, sink: &mut dyn PageSink) -> Result<PageId> {
        self.finish_from(sink, 0)
    }

    pub(super) fn finish_from(&mut self, sink: &mut dyn PageSink, start_lvl: usize) -> Result<PageId> {
        if self.levels.len() <= start_lvl {
            return Ok(PageId::NONE);
        }
        let mut lvl = start_lvl;
        loop {
            let kind = kind_of(lvl);
            let is_top = self.levels.len() == lvl + 1;
            let held = self.levels[lvl].held.take();
            let open = std::mem::take(&mut self.levels[lvl].open);
            let open_bytes = self.levels[lvl].open_bytes;
            let Some(held) = held else {
                // Nothing was closed at this level, so it holds the only node and it is the root.
                if !is_top {
                    return Err(PgError::internal("bulk build level bookkeeping is inconsistent"));
                }
                return write_items(sink, lvl, open, self.page_size);
            };
            let (first, second) = if open_bytes < self.min_fill {
                let mut all = held;
                all.extend(open);
                rebalance(kind, all, self.page_size)?
            } else {
                (held, Some(open))
            };
            if second.is_none() && is_top {
                return write_items(sink, lvl, first, self.page_size);
            }
            self.emit(sink, lvl, first)?;
            if let Some(second) = second {
                self.emit(sink, lvl, second)?;
            }
            lvl += 1;
        }
    }
}
