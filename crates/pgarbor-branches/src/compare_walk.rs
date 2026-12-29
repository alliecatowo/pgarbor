use super::{KeyDiffSample, SpaceDiff, SpaceKind};
use crate::options::CompareOptions;
use pgarbor_common::{PageId, PgError, Result, RowHeader};
use pgarbor_storage::btree::node::{decode_node, InternalNode, LeafNode, LeafValue, LeafValueRef, Node};
use pgarbor_storage::btree::read::materialize;
use pgarbor_storage::{PageSource, Snapshot, TreeSnapshot};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt::Write as _;

/// Deepest tree a cursor follows before reporting a cycle (matches storage's walkers).
const MAX_DEPTH: usize = 64;

/// One decoded node on a cursor stack.
enum Frame {
    /// `lb` is the lower bound inherited by child 0 (empty = unbounded below).
    Internal { node: InternalNode, lb: Vec<u8>, next: usize },
    Leaf { node: LeafNode, next: usize },
}

/// What a settled cursor is positioned at.
enum Peek<'c> {
    End,
    /// Next pending subtree: page, lower bound of its key range, level (leaf = 0).
    Subtree { id: PageId, lb: &'c [u8], level: u16 },
    Entry { key: &'c [u8], value: &'c LeafValue },
}

/// In-order cursor over one tree, able to hand out whole unread subtrees.
struct Cursor<'a> {
    snap: &'a Snapshot,
    stack: Vec<Frame>,
    /// Only keys from here on are visited (empty = all).
    lower: Vec<u8>,
    /// Only keys below this are visited.
    upper: Option<Vec<u8>>,
}

impl<'a> Cursor<'a> {
    fn new(snap: &'a Snapshot, root: PageId) -> Result<Cursor<'a>> {
        Cursor::within(snap, root, Vec::new(), None)
    }

    /// A cursor over the keys in `[lower, upper)`. Subtrees outside are not read.
    fn within(snap: &'a Snapshot, root: PageId, lower: Vec<u8>, upper: Option<Vec<u8>>) -> Result<Cursor<'a>> {
        let mut c = Cursor { snap, stack: Vec::new(), lower, upper };
        if !root.is_none() {
            c.push_node(root, Vec::new())?;
        }
        Ok(c)
    }

    fn push_node(&mut self, id: PageId, lb: Vec<u8>) -> Result<()> {
        if self.stack.len() > MAX_DEPTH {
            return Err(PgError::corruption("b-tree too deep, possible cycle"));
        }
        let page = self.snap.read_page(id)?;
        match decode_node(&page)? {
            Node::Leaf(node) => self.stack.push(Frame::Leaf { node, next: 0 }),
            Node::Internal(node) => self.stack.push(Frame::Internal { node, lb, next: 0 }),
        }
        Ok(())
    }

    /// Pop exhausted frames so the top (if any) has a pending item, and pass what is below `lower`.
    fn settle(&mut self) {
        let lower = self.lower.as_slice();
        loop {
            let done = match self.stack.last_mut() {
                None => break,
                Some(Frame::Internal { node, next, .. }) => {
                    // A child ends where the next one starts.
                    while node.entries.get(*next).is_some_and(|e| e.key.as_slice() <= lower) {
                        *next += 1;
                    }
                    *next >= node.num_children()
                }
                Some(Frame::Leaf { node, next }) => {
                    while node.entries.get(*next).is_some_and(|e| e.key.as_slice() < lower) {
                        *next += 1;
                    }
                    *next >= node.entries.len()
                }
            };
            if done {
                self.stack.pop();
            } else {
                break;
            }
        }
    }

    /// Requires a settled cursor.
    fn peek(&self) -> Peek<'_> {
        let next = self.pending();
        let from = match &next {
            Peek::End => return next,
            Peek::Subtree { lb, .. } => *lb,
            Peek::Entry { key, .. } => *key,
        };
        if self.upper.as_deref().is_some_and(|upper| from >= upper) {
            return Peek::End;
        }
        next
    }

    fn pending(&self) -> Peek<'_> {
        match self.stack.last() {
            None => Peek::End,
            Some(Frame::Internal { node, lb, next }) => Peek::Subtree {
                id: node.child_at(*next),
                lb: if *next == 0 { lb.as_slice() } else { node.entries[*next - 1].key.as_slice() },
                level: node.level.saturating_sub(1),
            },
            Some(Frame::Leaf { node, next }) => {
                let e = &node.entries[*next];
                Peek::Entry { key: e.key.as_slice(), value: &e.value }
            }
        }
    }

    /// Step past the pending item (a leaf entry, or a whole subtree without reading it).
    fn advance(&mut self) {
        match self.stack.last_mut() {
            Some(Frame::Internal { next, .. }) | Some(Frame::Leaf { next, .. }) => *next += 1,
            None => {}
        }
    }

    /// Read the pending subtree and make it the new top of stack.
    fn descend(&mut self) -> Result<()> {
        let (id, lb) = match self.stack.last_mut() {
            Some(Frame::Internal { node, lb, next }) => {
                let id = node.child_at(*next);
                let l = if *next == 0 { lb.clone() } else { node.entries[*next - 1].key.clone() };
                *next += 1;
                (id, l)
            }
            _ => return Err(PgError::internal("tree cursor cannot descend from a leaf")),
        };
        self.push_node(id, lb)
    }
}

#[derive(Clone, Copy)]
enum Change {
    OnlyA,
    OnlyB,
    Changed,
}

/// Difference accumulator with the `max_differences` / sampling limits.
struct Acc<'v> {
    spaces: BTreeMap<SpaceKind, SpaceDiff>,
    total: u64,
    max: u64,
    samples: usize,
    truncated: bool,
    visit: &'v mut dyn FnMut(&[u8]),
}

impl Acc<'_> {
    /// Count one difference; `false` means the limit was hit and the walk must stop.
    fn record(&mut self, key: &[u8], change: Change) -> bool {
        // Not content, like the headers whose slots it numbers.
        if pgarbor_common::rowver::is_version_key(key) {
            return true;
        }
        // Planner statistics are no change anybody made: ANALYZE, and the background worker, write them.
        if pgarbor_common::stats_keys::is_stats_key(key) {
            return true;
        }
        if self.total >= self.max {
            self.truncated = true;
            return false;
        }
        self.total += 1;
        (self.visit)(key);
        let space = SpaceKind::of_key(key);
        let d = self.spaces.entry(space).or_insert_with(|| SpaceDiff {
            space,
            only_in_a: 0,
            only_in_b: 0,
            changed: 0,
            samples: Vec::new(),
        });
        let name = match change {
            Change::OnlyA => {
                d.only_in_a += 1;
                "only_in_a"
            }
            Change::OnlyB => {
                d.only_in_b += 1;
                "only_in_b"
            }
            Change::Changed => {
                d.changed += 1;
                "changed"
            }
        };
        if d.samples.len() < self.samples {
            let mut key_hex = String::with_capacity(key.len() * 2);
            for byte in key {
                let _ = write!(key_hex, "{byte:02x}");
            }
            d.samples.push(KeyDiffSample { key_hex, change: name.to_string() });
        }
        true
    }
}

fn value_ref(v: &LeafValue) -> LeafValueRef<'_> {
    match v {
        LeafValue::Inline(b) => LeafValueRef::Inline(b.as_slice()),
        LeafValue::Overflow { first, len } => LeafValueRef::Overflow { first: *first, len: *len },
    }
}

/// True when two values of `key` hold the same content. Rows of relations differ by their tuple only: the
/// version header (`pgarbor_common::RowHeader`) says who wrote a row and where it was, not what it is.
fn same_content(snap: &Snapshot, key: &[u8], a: &LeafValue, b: &LeafValue) -> Result<bool> {
    if values_equal(snap, a, b)? {
        return Ok(true);
    }
    let versioned = matches!(SpaceKind::of_key(key), SpaceKind::Relation(_));
    if !versioned || a.value_len().abs_diff(b.value_len()) > pgarbor_common::rowver::MAX_HEADER as _ {
        return Ok(false);
    }
    let (a, b) = (materialize(snap, value_ref(a))?, materialize(snap, value_ref(b))?);
    Ok(RowHeader::content(&a)? == RowHeader::content(&b)?)
}

/// Logical value equality; shared overflow chains compare equal without being read.
fn values_equal(snap: &Snapshot, a: &LeafValue, b: &LeafValue) -> Result<bool> {
    match (a, b) {
        (LeafValue::Inline(x), LeafValue::Inline(y)) => Ok(x == y),
        (LeafValue::Overflow { first: f1, len: l1 }, LeafValue::Overflow { first: f2, len: l2 })
            if f1 == f2 && l1 == l2 =>
        {
            Ok(true)
        }
        _ => {
            if a.value_len() != b.value_len() {
                return Ok(false);
            }
            let x = materialize(snap, value_ref(a))?;
            let y = materialize(snap, value_ref(b))?;
            Ok(x == y)
        }
    }
}

#[derive(Clone, Copy)]
enum Act {
    Done,
    SkipBoth,
    DescA,
    DescB,
    DescBoth,
    EmitA,
    EmitB,
    Same,
    Differ,
}

/// Structural diff of two trees of the same snapshot (algorithm in the module docs). Returns the
/// per-space diffs (sorted, empty spaces omitted) and the `truncated` flag.
pub fn diff_trees(snap: &Snapshot, a: PageId, b: PageId, opts: &CompareOptions) -> Result<(Vec<SpaceDiff>, bool)> {
    walk_diff(snap, a, b, opts, &mut |_| {})
}

/// [`diff_trees`], also handing every counted key to `visit`.
pub(super) fn walk_diff(
    snap: &Snapshot,
    a: PageId,
    b: PageId,
    opts: &CompareOptions,
    visit: &mut dyn FnMut(&[u8]),
) -> Result<(Vec<SpaceDiff>, bool)> {
    if a == b {
        return Ok((Vec::new(), false));
    }
    let mut acc = Acc {
        spaces: BTreeMap::new(),
        total: 0,
        max: opts.max_differences,
        samples: opts.samples_per_space,
        truncated: false,
        visit,
    };
    walk(
        Cursor::new(snap, a)?,
        Cursor::new(snap, b)?,
        true,
        &|key, a, b| same_content(snap, key, a, b),
        &mut |key, change| acc.record(key, change),
    )?;
    Ok((acc.spaces.into_values().collect(), acc.truncated))
}

/// The keys in `[lower, upper)` stored with other bytes, or only once, in two snapshots of one tree, in
/// key order. Rows count as changed when only their version header differs. The cost follows the number
/// of changes, except across a compaction, which gives every page a new place.
pub fn changed_keys(a: &TreeSnapshot, b: &TreeSnapshot, lower: &[u8], upper: Option<&[u8]>) -> Result<Vec<Vec<u8>>> {
    let (sa, sb) = (a.snapshot(), b.snapshot());
    let shared_pages = std::sync::Arc::ptr_eq(sa.pager(), sb.pager());
    let mut out = Vec::new();
    if shared_pages && a.root() == b.root() {
        return Ok(out);
    }
    let cursor = |snap, root| Cursor::within(snap, root, lower.to_vec(), upper.map(<[u8]>::to_vec));
    walk(
        cursor(sa, a.root())?,
        cursor(sb, b.root())?,
        shared_pages,
        &|_, x, y| {
            if shared_pages {
                return values_equal(sb, x, y);
            }
            Ok(x.value_len() == y.value_len() && materialize(sa, value_ref(x))? == materialize(sb, value_ref(y))?)
        },
        &mut |key, _| {
            if !pgarbor_common::rowver::is_version_key(key) {
                out.push(key.to_vec());
            }
            true
        },
    )?;
    Ok(out)
}

type ValueEq<'a> = &'a (dyn Fn(&[u8], &LeafValue, &LeafValue) -> Result<bool> + 'a);
/// Merge two cursors in key order and hand every difference to `emit`, until it returns false.
/// `shared_pages`: a page id means the same page in both trees, so that common subtrees are skipped unread.
fn walk(
    mut ca: Cursor<'_>,
    mut cb: Cursor<'_>,
    shared_pages: bool,
    same: ValueEq<'_>, emit: &mut dyn FnMut(&[u8], Change) -> bool,
) -> Result<()> {
    loop {
        ca.settle();
        cb.settle();
        let act = match (ca.peek(), cb.peek()) {
            (Peek::End, Peek::End) => Act::Done,
            (Peek::Subtree { id: ia, lb: la, level: lva }, Peek::Subtree { id: ib, lb: lbb, level: lvb }) => {
                if shared_pages && ia == ib {
                    Act::SkipBoth
                } else {
                    match la.cmp(lbb) {
                        Ordering::Less => Act::DescA,
                        Ordering::Greater => Act::DescB,
                        Ordering::Equal => match lva.cmp(&lvb) {
                            Ordering::Greater => Act::DescA,
                            Ordering::Less => Act::DescB,
                            Ordering::Equal => Act::DescBoth,
                        },
                    }
                }
            }
            (Peek::Subtree { .. }, Peek::End) => Act::DescA,
            (Peek::End, Peek::Subtree { .. }) => Act::DescB,
            (Peek::Subtree { lb, .. }, Peek::Entry { key, .. }) => {
                if lb <= key {
                    Act::DescA
                } else {
                    Act::EmitB
                }
            }
            (Peek::Entry { key, .. }, Peek::Subtree { lb, .. }) => {
                if lb <= key {
                    Act::DescB
                } else {
                    Act::EmitA
                }
            }
            (Peek::Entry { .. }, Peek::End) => Act::EmitA,
            (Peek::End, Peek::Entry { .. }) => Act::EmitB,
            (Peek::Entry { key: ka, value: va }, Peek::Entry { key: kb, value: vb }) => match ka.cmp(kb) {
                Ordering::Less => Act::EmitA,
                Ordering::Greater => Act::EmitB,
                Ordering::Equal => {
                    if same(ka, va, vb)? {
                        Act::Same
                    } else {
                        Act::Differ
                    }
                }
            },
        };
        match act {
            Act::Done => break,
            Act::SkipBoth => {
                ca.advance();
                cb.advance();
            }
            Act::DescA => ca.descend()?,
            Act::DescB => cb.descend()?,
            Act::DescBoth => {
                ca.descend()?;
                cb.descend()?;
            }
            Act::EmitA => {
                let go = match ca.peek() {
                    Peek::Entry { key, .. } => emit(key, Change::OnlyA),
                    _ => true,
                };
                if !go {
                    break;
                }
                ca.advance();
            }
            Act::EmitB => {
                let go = match cb.peek() {
                    Peek::Entry { key, .. } => emit(key, Change::OnlyB),
                    _ => true,
                };
                if !go {
                    break;
                }
                cb.advance();
            }
            Act::Same => {
                ca.advance();
                cb.advance();
            }
            Act::Differ => {
                let go = match ca.peek() {
                    Peek::Entry { key, .. } => emit(key, Change::Changed),
                    _ => true,
                };
                if !go {
                    break;
                }
                ca.advance();
                cb.advance();
            }
        }
    }
    Ok(())
}
