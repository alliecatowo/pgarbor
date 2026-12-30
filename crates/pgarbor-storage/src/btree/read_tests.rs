//! Tests for B+tree point lookups, range visitors, and forward/reverse iterators.

use super::*;
use crate::btree::node::{InternalEntry, InternalNode, LeafEntry, LeafNode, LeafValue};
use crate::btree::overflow::write_overflow;
use crate::format::page::Page;
use crate::pager::PageSink;
use pgarbor_common::CommitSeq;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

const PS: u32 = 4096;

#[derive(Default)]
struct Store {
    pages: HashMap<u64, PageRef>,
    next: u64,
}

impl PageSource for Store {
    fn page_size(&self) -> u32 {
        PS
    }
    fn read_page(&self, id: PageId) -> Result<PageRef> {
        self.pages.get(&id.0).cloned().ok_or_else(|| error::invalid_page(id, "missing page"))
    }
}

impl PageSink for Store {
    fn alloc_page(&mut self) -> Result<PageId> {
        self.next += 1;
        Ok(PageId(self.next))
    }
    fn write_page(&mut self, id: PageId, kind: PageKind, payload: Vec<u8>) -> Result<()> {
        self.pages.insert(id.0, Arc::new(Page { id, kind, commit_seq: CommitSeq(1), payload }));
        Ok(())
    }
    fn is_private(&self, _id: PageId) -> bool {
        false
    }
    fn release_page(&mut self, id: PageId) -> Result<()> {
        self.pages.remove(&id.0);
        Ok(())
    }
}

fn inline(k: &str, v: &str) -> LeafEntry {
    LeafEntry { key: k.as_bytes().to_vec(), value: LeafValue::Inline(v.as_bytes().to_vec()) }
}

fn put_leaf(st: &mut Store, entries: Vec<LeafEntry>) -> PageId {
    let p = LeafNode { entries }.encode(PS).unwrap();
    st.write_new(PageKind::Leaf, p).unwrap()
}

fn put_internal(st: &mut Store, level: u16, first: PageId, rest: Vec<(&str, PageId)>) -> PageId {
    let n = InternalNode {
        level,
        first_child: first,
        entries: rest.into_iter().map(|(k, c)| InternalEntry { key: k.as_bytes().to_vec(), child: c }).collect(),
    };
    st.write_new(PageKind::Internal, n.encode(PS).unwrap()).unwrap()
}

type BuiltTree = (Store, PageId, BTreeMap<Vec<u8>, Vec<u8>>, Vec<u8>);

/// Leaves {b,d} {f,h} {j,l}; "l" is an overflow value.
fn build() -> BuiltTree {
    let mut st = Store::default();
    let big: Vec<u8> = (0..20_000u32).map(|i| (i % 251) as u8).collect();
    let first = write_overflow(&mut st, &big).unwrap();
    let l1 = put_leaf(&mut st, vec![inline("b", "1"), inline("d", "2")]);
    let l2 = put_leaf(&mut st, vec![inline("f", "3"), inline("h", "4")]);
    let l3 = put_leaf(
        &mut st,
        vec![inline("j", "5"), LeafEntry { key: b"l".to_vec(), value: LeafValue::Overflow { first, len: big.len() as u32 } }],
    );
    let root = put_internal(&mut st, 1, l1, vec![("f", l2), ("j", l3)]);
    let mut m = BTreeMap::new();
    for (k, v) in [("b", "1"), ("d", "2"), ("f", "3"), ("h", "4"), ("j", "5")] {
        m.insert(k.as_bytes().to_vec(), v.as_bytes().to_vec());
    }
    m.insert(b"l".to_vec(), big.clone());
    (st, root, m, big)
}

fn model(m: &BTreeMap<Vec<u8>, Vec<u8>>, lo: Bound<&[u8]>, hi: Bound<&[u8]>) -> Vec<(Vec<u8>, Vec<u8>)> {
    m.iter()
        .filter(|(k, _)| match lo {
            Bound::Unbounded => true,
            Bound::Included(l) => k.as_slice() >= l,
            Bound::Excluded(l) => k.as_slice() > l,
        })
        .filter(|(k, _)| match hi {
            Bound::Unbounded => true,
            Bound::Included(u) => k.as_slice() <= u,
            Bound::Excluded(u) => k.as_slice() < u,
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

#[test]
fn get_hits_and_misses() {
    let (st, root, m, big) = build();
    for (k, v) in &m {
        assert_eq!(get(&st, root, k).unwrap().as_ref(), Some(v));
    }
    assert_eq!(get(&st, root, b"l").unwrap().unwrap(), big);
    let misses: [&[u8]; 8] = [b"a", b"c", b"e", b"g", b"i", b"k", b"m", b""];
    for k in misses {
        assert_eq!(get(&st, root, k).unwrap(), None);
    }
    assert_eq!(get(&st, PageId::NONE, b"b").unwrap(), None);
}

#[test]
fn all_bound_combinations_match_model() {
    let (st, root, m, _) = build();
    let probes: [&[u8]; 14] = [b"", b"a", b"b", b"c", b"d", b"e", b"f", b"g", b"h", b"i", b"j", b"k", b"l", b"m"];
    let mut lows: Vec<Bound<&[u8]>> = vec![Bound::Unbounded];
    let mut highs: Vec<Bound<&[u8]>> = vec![Bound::Unbounded];
    for p in probes {
        lows.push(Bound::Included(p));
        lows.push(Bound::Excluded(p));
        highs.push(Bound::Included(p));
        highs.push(Bound::Excluded(p));
    }
    for lo in &lows {
        for hi in &highs {
            let got: Vec<_> = RangeIter::new(&st, root, *lo, *hi).unwrap().map(|r| r.unwrap()).collect();
            assert_eq!(got, model(&m, *lo, *hi), "lo={lo:?} hi={hi:?}");
        }
    }
}

#[test]
fn empty_tree_and_single_leaf_root() {
    let st = Store::default();
    let mut it = RangeIter::new(&st, PageId::NONE, Bound::Unbounded, Bound::Unbounded).unwrap();
    assert!(it.next().is_none());
    let mut st = Store::default();
    let root = put_leaf(&mut st, vec![inline("a", "1"), inline("b", "2")]);
    let got: Vec<_> = RangeIter::new(&st, root, Bound::Excluded(&b"a"[..]), Bound::Unbounded)
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(got, vec![(b"b".to_vec(), b"2".to_vec())]);
    assert_eq!(get(&st, root, b"a").unwrap(), Some(b"1".to_vec()));
}

#[test]
fn wrong_child_level_is_rejected() {
    let mut st = Store::default();
    let l1 = put_leaf(&mut st, vec![inline("a", "1")]);
    let l2 = put_leaf(&mut st, vec![inline("m", "2")]);
    // Level 2 root whose children are leaves (should be level 1).
    let root = put_internal(&mut st, 2, l1, vec![("m", l2)]);
    assert!(get(&st, root, b"a").is_err());
    assert!(RangeIter::new(&st, root, Bound::Unbounded, Bound::Unbounded).is_err());
    assert!(RevIter::new(&st, root, Bound::Unbounded, Bound::Unbounded).is_err());
}

#[test]
fn overflow_page_where_node_expected() {
    let mut st = Store::default();
    let first = write_overflow(&mut st, &vec![7u8; 10_000]).unwrap();
    assert!(get(&st, first, b"x").is_err());
    assert!(RevIter::new(&st, first, Bound::Unbounded, Bound::Unbounded).is_err());
}

#[test]
fn rev_all_bound_combinations_match_model() {
    let (st, root, m, big) = build();
    let probes: [&[u8]; 14] = [b"", b"a", b"b", b"c", b"d", b"e", b"f", b"g", b"h", b"i", b"j", b"k", b"l", b"m"];
    let mut lows: Vec<Bound<&[u8]>> = vec![Bound::Unbounded];
    let mut highs: Vec<Bound<&[u8]>> = vec![Bound::Unbounded];
    for p in probes {
        lows.push(Bound::Included(p));
        lows.push(Bound::Excluded(p));
        highs.push(Bound::Included(p));
        highs.push(Bound::Excluded(p));
    }
    for lo in &lows {
        for hi in &highs {
            let mut expected = model(&m, *lo, *hi);
            expected.reverse();
            let got: Vec<_> = RevIter::new(&st, root, *lo, *hi).unwrap().map(|r| r.unwrap()).collect();
            assert_eq!(got, expected, "lo={lo:?} hi={hi:?}");
        }
    }
    let first = RevIter::new(&st, root, Bound::Unbounded, Bound::Unbounded).unwrap().next().unwrap().unwrap();
    assert_eq!(first, (b"l".to_vec(), big));
}

#[test]
fn rev_empty_tree_single_leaf_and_empty_leaf() {
    let st = Store::default();
    assert!(RevIter::new(&st, PageId::NONE, Bound::Unbounded, Bound::Unbounded).unwrap().next().is_none());

    let mut st = Store::default();
    let root = put_leaf(&mut st, vec![inline("a", "1"), inline("b", "2")]);
    let got: Vec<_> = RevIter::new(&st, root, Bound::Unbounded, Bound::Excluded(&b"b"[..]))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(got, vec![(b"a".to_vec(), b"1".to_vec())]);

    // Internal tree with an empty leaf and a separator whose key was deleted.
    let l1 = put_leaf(&mut st, vec![inline("a", "1"), inline("c", "2")]);
    let l2 = put_leaf(&mut st, vec![]);
    let l3 = put_leaf(&mut st, vec![inline("k", "3")]);
    let root = put_internal(&mut st, 1, l1, vec![("f", l2), ("j", l3)]);
    let got: Vec<_> = RevIter::new(&st, root, Bound::Unbounded, Bound::Included(&b"j"[..]))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(got, vec![(b"c".to_vec(), b"2".to_vec()), (b"a".to_vec(), b"1".to_vec())]);
    let got: Vec<_> = RevIter::new(&st, root, Bound::Unbounded, Bound::Unbounded)
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(
        got,
        vec![
            (b"k".to_vec(), b"3".to_vec()),
            (b"c".to_vec(), b"2".to_vec()),
            (b"a".to_vec(), b"1".to_vec()),
        ]
    );
}

#[test]
fn rev_matches_fwd_across_splits_deletes_and_laziness() {
    use crate::btree::{delete, insert};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Counted<'a>(&'a Store, AtomicUsize);
    impl PageSource for Counted<'_> {
        fn page_size(&self) -> u32 {
            self.0.page_size()
        }
        fn read_page(&self, id: PageId) -> Result<PageRef> {
            self.1.fetch_add(1, Ordering::Relaxed);
            self.0.read_page(id)
        }
    }

    let mut st = Store::default();
    let mut root = PageId::NONE;
    let mut m = BTreeMap::new();
    for i in 0u32..1500 {
        let k = format!("k{i:05}").into_bytes();
        let v = format!("v{i:05}-{}", "x".repeat(20)).into_bytes();
        root = insert::put(&mut st, root, &k, &v).unwrap().root;
        m.insert(k, v);
    }
    // Delete a third of the keys across leaves and internal boundaries.
    for i in (0u32..1500).step_by(3) {
        let k = format!("k{i:05}").into_bytes();
        root = delete::delete(&mut st, root, &k).unwrap().root;
        m.remove(&k);
    }

    // Lazy: reading the single highest key visits only one root-to-leaf path (far fewer than all pages).
    let counted = Counted(&st, AtomicUsize::new(0));
    let top = RevIter::new(&counted, root, Bound::Unbounded, Bound::Unbounded).unwrap().next().unwrap().unwrap();
    assert_eq!(top, m.iter().next_back().map(|(k, v)| (k.clone(), v.clone())).unwrap());
    let reads = counted.1.into_inner();
    assert!(reads <= 8, "expected O(height) page reads for top entry, got {reads}");

    // Full equality and bounded slices across splits.
    let mut expected: Vec<_> = m.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    expected.reverse();
    let got: Vec<_> = RevIter::new(&st, root, Bound::Unbounded, Bound::Unbounded).unwrap().map(|r| r.unwrap()).collect();
    assert_eq!(got, expected);

    let probes: Vec<Vec<u8>> = [0u32, 1, 150, 500, 999, 1499, 2000]
        .into_iter()
        .map(|i| format!("k{i:05}").into_bytes())
        .collect();
    for lo in &probes {
        for hi in &probes {
            for l in [Bound::Included(lo.as_slice()), Bound::Excluded(lo.as_slice())] {
                for h in [Bound::Included(hi.as_slice()), Bound::Excluded(hi.as_slice())] {
                    let mut fwd: Vec<_> = RangeIter::new(&st, root, l, h).unwrap().map(|r| r.unwrap()).collect();
                    fwd.reverse();
                    let rev: Vec<_> = RevIter::new(&st, root, l, h).unwrap().map(|r| r.unwrap()).collect();
                    assert_eq!(rev, fwd, "lo={l:?} hi={h:?}");
                }
            }
        }
    }
}

#[test]
fn rev_advance_loading_skips_overflow_reads() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Counted<'a>(&'a Store, AtomicUsize);
    impl PageSource for Counted<'_> {
        fn page_size(&self) -> u32 {
            self.0.page_size()
        }
        fn read_page(&self, id: PageId) -> Result<PageRef> {
            self.1.fetch_add(1, Ordering::Relaxed);
            self.0.read_page(id)
        }
    }

    let (st, root, _m, _big) = build();
    let counted = Counted(&st, AtomicUsize::new(0));
    let mut it = RevIter::new(&counted, root, Bound::Unbounded, Bound::Unbounded).unwrap();
    let (k, v) = it.advance_loading(&|key| key != b"l").unwrap().unwrap();
    assert_eq!((k, v), (b"l".to_vec(), Vec::new()));
    // Only root + rightmost leaf (2 pages), zero overflow pages.
    assert_eq!(counted.1.into_inner(), 2);
}

#[test]
fn get_direct_enforces_depth_limit_and_corruption_checks() {
    // Cycle of internal pages: root points to itself at level 2 (Wait: level must decrement,
    // so build a chain of 66 internal nodes).
    let mut st = Store::default();
    let mut child = put_leaf(&mut st, vec![inline("a", "1")]);
    for lvl in 1..=65u16 {
        child = put_internal(&mut st, lvl, child, vec![("z", child)]);
    }
    let err = get(&st, child, b"a").unwrap_err();
    assert_eq!(err.sqlstate, pgarbor_common::SqlState::DATA_CORRUPTED);
    assert_eq!(err.detail.as_deref(), Some("b-tree too deep, possible cycle"));

    // Leaf found where internal level 1 expected.
    let mut st = Store::default();
    let leaf = put_leaf(&mut st, vec![inline("a", "1")]);
    let root = put_internal(&mut st, 2, leaf, vec![("m", leaf)]);
    let err = get(&st, root, b"a").unwrap_err();
    assert_eq!(err.detail.as_deref(), Some("expected level 1, found 0"));

    // Truncated internal node header.
    let bad = st.write_new(PageKind::Internal, vec![1, 0, 0]).unwrap();
    let err = get(&st, bad, b"a").unwrap_err();
    assert_eq!(err.detail.as_deref(), Some("truncated internal header"));

    // Corrupted leaf cell on the probed path with null overflow pointer.
    let mut bad_leaf = vec![1, 0, 0, 0, 6, 0, 1, 0, 1, 4, 0, 0, 0, b'k'];
    bad_leaf.extend_from_slice(&0u64.to_le_bytes());
    let bad_leaf_id = st.write_new(PageKind::Leaf, bad_leaf).unwrap();
    let err = get(&st, bad_leaf_id, b"k").unwrap_err();
    assert_eq!(err.detail.as_deref(), Some("cell 0 has null overflow pointer"));

    // Corrupted cell out of bounds on the probed path in an internal node.
    let mut bad_int = put_internal(&mut st, 1, leaf, vec![("m", leaf)]);
    let mut payload = st.read_page(bad_int).unwrap().payload.clone();
    payload[12..14].copy_from_slice(&2u16.to_le_bytes());
    bad_int = st.write_new(PageKind::Internal, payload).unwrap();
    let err = get(&st, bad_int, b"a").unwrap_err();
    assert_eq!(err.detail.as_deref(), Some("cell 0 out of bounds"));
}

#[test]
fn get_direct_does_not_populate_parsed_cache() {
    let (st, root, m, _) = build();
    // Clear any slot collision entries for root, then confirm `get` leaves PARSED untouched
    // for freshly read pages while returning exact values.
    let slot = (root.0 % PARSED_SLOTS as u64) as usize;
    PARSED.with_borrow_mut(|c| c[slot] = None);
    for (k, v) in &m {
        assert_eq!(get(&st, root, k).unwrap().as_ref(), Some(v));
    }
    let cached = PARSED.with_borrow(|c| c[slot].is_some());
    assert!(!cached, "btree::read::get must bypass PARSED thread-local cache");
}

#[test]
fn visit_range_all_bounds_overflow_and_early_stop() {
    let (st, root, m, big) = build();
    let probes: [&[u8]; 14] = [b"", b"a", b"b", b"c", b"d", b"e", b"f", b"g", b"h", b"i", b"j", b"k", b"l", b"m"];
    let mut lows: Vec<Bound<&[u8]>> = vec![Bound::Unbounded];
    let mut highs: Vec<Bound<&[u8]>> = vec![Bound::Unbounded];
    for p in probes {
        lows.push(Bound::Included(p));
        lows.push(Bound::Excluded(p));
        highs.push(Bound::Included(p));
        highs.push(Bound::Excluded(p));
    }
    for lo in &lows {
        for hi in &highs {
            let mut got = Vec::new();
            visit_range(&st, root, *lo, *hi, &mut |k, v| {
                got.push((k.to_vec(), v.to_vec()));
                Ok(true)
            })
            .unwrap();
            assert_eq!(got, model(&m, *lo, *hi), "lo={lo:?} hi={hi:?}");
        }
    }
    // Empty tree.
    let mut seen = 0usize;
    visit_range(&st, PageId::NONE, Bound::Unbounded, Bound::Unbounded, &mut |_, _| {
        seen += 1;
        Ok(true)
    })
    .unwrap();
    assert_eq!(seen, 0);
    // Overflow value matches verbatim.
    let mut ovf = Vec::new();
    visit_range(&st, root, Bound::Included(&b"l"[..]), Bound::Included(&b"l"[..]), &mut |k, v| {
        ovf.push((k.to_vec(), v.to_vec()));
        Ok(true)
    })
    .unwrap();
    assert_eq!(ovf, vec![(b"l".to_vec(), big)]);
    // Early termination stops after 2 entries.
    let mut early = Vec::new();
    visit_range(&st, root, Bound::Unbounded, Bound::Unbounded, &mut |k, v| {
        early.push((k.to_vec(), v.to_vec()));
        Ok(early.len() < 2)
    })
    .unwrap();
    assert_eq!(early, vec![(b"b".to_vec(), b"1".to_vec()), (b"d".to_vec(), b"2".to_vec())]);
}
