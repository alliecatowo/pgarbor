use super::*;
use crate::btree::insert::put;
use crate::btree::node::{InternalView, LeafView};
use crate::btree::read::{get, RangeIter};
use crate::pager::PageSource;
use crate::format::consts::PageKind;
use crate::format::page::{Page, PageRef};
use pgarbor_common::CommitSeq;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

const PS: u32 = 4096;

struct MemSink {
    pages: HashMap<u64, (PageKind, Vec<u8>)>,
    private: HashSet<u64>,
    free: Vec<u64>,
    next: u64,
    writes: usize,
}

impl MemSink {
    fn new() -> MemSink {
        MemSink { pages: HashMap::new(), private: HashSet::new(), free: Vec::new(), next: 1, writes: 0 }
    }
    /// Simulate a commit: every page becomes shared.
    fn commit(&mut self) {
        self.private.clear();
        self.free.clear();
    }
}

impl PageSource for MemSink {
    fn page_size(&self) -> u32 {
        PS
    }
    fn read_page(&self, id: PageId) -> Result<PageRef> {
        match self.pages.get(&id.0) {
            Some((kind, payload)) => {
                Ok(Arc::new(Page { id, kind: *kind, commit_seq: CommitSeq(1), payload: payload.clone() }))
            }
            None => Err(error::invalid_page(id, "no such page")),
        }
    }
}

impl PageSink for MemSink {
    fn alloc_page(&mut self) -> Result<PageId> {
        let id = match self.free.pop() {
            Some(id) => id,
            None => {
                let id = self.next;
                self.next += 1;
                id
            }
        };
        self.private.insert(id);
        Ok(PageId(id))
    }
    fn write_page(&mut self, id: PageId, kind: PageKind, payload: Vec<u8>) -> Result<()> {
        if !self.private.contains(&id.0) {
            return Err(PgError::internal("write to shared page"));
        }
        self.writes += 1;
        self.pages.insert(id.0, (kind, payload));
        Ok(())
    }
    fn is_private(&self, id: PageId) -> bool {
        self.private.contains(&id.0)
    }
    fn release_page(&mut self, id: PageId) -> Result<()> {
        if self.private.remove(&id.0) {
            self.free.push(id.0);
        }
        Ok(())
    }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

fn make_key(n: u64, pad: usize) -> Vec<u8> {
    let mut k = format!("key-{n:08}").into_bytes();
    k.extend(std::iter::repeat_n(b'x', pad));
    k
}

/// Returns (depth, keys in order) after checking all invariants below `page`.
fn check(
    sink: &MemSink,
    page: PageId,
    lo: Option<&[u8]>,
    hi: Option<&[u8]>,
    is_root: bool,
    out: &mut Vec<Vec<u8>>,
) -> u16 {
    let pg = sink.read_page(page).unwrap();
    match pg.kind {
        PageKind::Leaf => {
            let v = LeafView::parse(page, &pg.payload).unwrap();
            assert!(is_root || !v.is_empty(), "empty non-root leaf");
            for i in 0..v.len() {
                let k = v.key(i);
                if let Some(lo) = lo {
                    assert!(k >= lo, "key below lower bound");
                }
                if let Some(hi) = hi {
                    assert!(k < hi, "key above upper bound");
                }
                out.push(k.to_vec());
            }
            0
        }
        PageKind::Internal => {
            let v = InternalView::parse(page, &pg.payload).unwrap();
            assert!(!v.is_empty(), "internal node without separators");
            let mut level = None;
            for c in 0..v.num_children() {
                let clo = if c == 0 { lo } else { Some(v.key(c - 1)) };
                let chi = if c == v.len() { hi } else { Some(v.key(c)) };
                let d = check(sink, v.child(c), clo, chi, false, out);
                match level {
                    None => level = Some(d),
                    Some(l) => assert_eq!(l, d, "non-uniform depth"),
                }
            }
            assert_eq!(level.unwrap() + 1, v.level());
            v.level()
        }
        k => panic!("unexpected page kind {k:?}"),
    }
}

fn verify(sink: &MemSink, root: PageId, model: &BTreeMap<Vec<u8>, Vec<u8>>) {
    if root.is_none() {
        assert!(model.is_empty());
        return;
    }
    let mut keys = Vec::new();
    check(sink, root, None, None, true, &mut keys);
    let expect: Vec<Vec<u8>> = model.keys().cloned().collect();
    assert_eq!(keys, expect);
    for (k, v) in model.iter().step_by(7) {
        assert_eq!(get(sink, root, k).unwrap().as_deref(), Some(v.as_slice()));
    }
}

#[test]
fn deleting_sorted_keys_takes_each_leaf_once() {
    let mut s = MemSink::new();
    let mut root = PageId::NONE;
    let key = |i: u32| format!("k{i:06}").into_bytes();
    for i in 0..20_000u32 {
        let value = if i % 997 == 0 { vec![7u8; 20_000] } else { i.to_le_bytes().to_vec() };
        root = put(&mut s, root, &key(i), &value).unwrap().root;
    }
    s.commit();
    // Every other key, some absent ones, and one long run that empties whole leaves.
    let gone: Vec<Vec<u8>> = (0..25_000u32).filter(|i| i % 2 == 0 || (3_000..15_000).contains(i)).map(key).collect();
    let keys: Vec<&[u8]> = gone.iter().map(Vec::as_slice).collect();
    let (root, removed) = delete_sorted(&mut s, root, &keys).unwrap();
    let left: Vec<Vec<u8>> = (0..20_000u32).filter(|i| i % 2 == 1 && !(3_000..15_000).contains(i)).map(key).collect();
    assert_eq!(removed, 20_000 - left.len() as u64);
    let found: Vec<Vec<u8>> =
        RangeIter::new(&s, root, Bound::Unbounded, Bound::Unbounded).unwrap().map(|p| p.unwrap().0).collect();
    assert_eq!(found, left);
    let keys: Vec<&[u8]> = left.iter().map(Vec::as_slice).collect();
    assert_eq!(delete_sorted(&mut s, root, &keys).unwrap(), (PageId::NONE, left.len() as u64));
}

#[test]
fn small_delete_and_absent() {
    let mut s = MemSink::new();
    let mut root = PageId::NONE;
    for k in [b"a", b"b", b"c"] {
        root = put(&mut s, root, k, b"v").unwrap().root;
    }
    s.commit();
    let w = s.writes;
    let r = delete(&mut s, root, b"zz").unwrap();
    assert!(!r.existed);
    assert_eq!(r.root, root);
    assert_eq!(s.writes, w, "absent key must not write");
    let r = delete(&mut s, root, b"b").unwrap();
    assert!(r.existed);
    assert_eq!(get(&s, r.root, b"b").unwrap(), None);
    assert_eq!(get(&s, r.root, b"a").unwrap().as_deref(), Some(&b"v"[..]));
    // The old root is untouched (copy-on-write).
    assert_eq!(get(&s, root, b"b").unwrap().as_deref(), Some(&b"v"[..]));
}

#[test]
fn delete_from_empty_tree() {
    let mut s = MemSink::new();
    let r = delete(&mut s, PageId::NONE, b"a").unwrap();
    assert!(!r.existed);
    assert!(r.root.is_none());
}

#[test]
fn random_interleavings_match_model() {
    for (seed, pad, shared) in [(1u64, 150usize, false), (7, 150, true), (99, 400, false), (12345, 30, true)] {
        // Deterministic seeds are listed in the table above; the multiply must wrap
        // (a plain `*` overflows u64 in debug builds for any seed >= 2).
        let mut rng = Rng(seed.wrapping_mul(0x9E3779B97F4A7C15) | 1);
        let mut s = MemSink::new();
        let mut root = PageId::NONE;
        let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
        for step in 0..4000u32 {
            let n = rng.next() % 600;
            let k = make_key(n, pad + (n as usize % 3) * 20);
            // Phases: insert-heavy, then delete-heavy.
            let insert = if step < 1800 { rng.next() % 10 < 7 } else { rng.next() % 10 < 3 };
            if insert {
                let vlen = if rng.next().is_multiple_of(40) { 3000 } else { (rng.next() % 50) as usize };
                let v = vec![(n % 251) as u8; vlen];
                root = put(&mut s, root, &k, &v).unwrap().root;
                model.insert(k, v);
            } else {
                let r = delete(&mut s, root, &k).unwrap();
                assert_eq!(r.existed, model.remove(&k).is_some());
                root = r.root;
            }
            if shared && step % 50 == 0 {
                s.commit();
            }
            if step % 97 == 0 {
                verify(&s, root, &model);
            }
        }
        verify(&s, root, &model);
        // Delete everything.
        let keys: Vec<Vec<u8>> = model.keys().cloned().collect();
        for (j, k) in keys.iter().enumerate() {
            let r = delete(&mut s, root, k).unwrap();
            assert!(r.existed);
            root = r.root;
            model.remove(k);
            if j % 53 == 0 {
                verify(&s, root, &model);
            }
        }
        assert!(root.is_none());
    }
}

#[test]
fn delete_all_yields_none() {
    let mut s = MemSink::new();
    let mut root = PageId::NONE;
    for n in 0..500 {
        root = put(&mut s, root, &make_key(n, 100), b"value").unwrap().root;
    }
    for n in (0..500).rev() {
        let r = delete(&mut s, root, &make_key(n, 100)).unwrap();
        assert!(r.existed);
        root = r.root;
    }
    assert!(root.is_none());
}

#[test]
fn range_delete_middle_prefix() {
    let mut s = MemSink::new();
    let mut root = PageId::NONE;
    let mut model = BTreeMap::new();
    for n in 0..3000u64 {
        let k = make_key(n, 10);
        root = put(&mut s, root, &k, b"v").unwrap().root;
        model.insert(k, b"v".to_vec());
    }
    let lo = make_key(500, 0);
    let hi = make_key(2500, 0);
    let r = delete_range(&mut s, root, Bound::Included(lo.as_slice()), Bound::Excluded(hi.as_slice())).unwrap();
    // Keys "key-00000500xxxxxxxxxx" >= lo; keys with n in 500..2500 are removed.
    assert_eq!(r.deleted, 2000);
    model.retain(|k, _| !(k.as_slice() >= lo.as_slice() && k.as_slice() < hi.as_slice()));
    verify(&s, r.root, &model);
    let all = delete_range(&mut s, r.root, Bound::Unbounded, Bound::Unbounded).unwrap();
    assert_eq!(all.deleted, 1000);
    assert!(all.root.is_none());
}

#[test]
fn batched_delete_200k_rewrites_each_leaf_once() {
    let mut s = MemSink::new();
    let data: Vec<(Vec<u8>, Vec<u8>)> = (0..200_000u32)
        .map(|i| (i.to_be_bytes().to_vec(), i.to_le_bytes().to_vec()))
        .collect();
    let mut it = data.iter().map(|(k, v)| Ok((k.clone(), v.clone())));
    let root = crate::btree::bulk::build_from_sorted(&mut s, &mut it).unwrap();
    s.commit();
    // Delete 199,990 keys in unsorted order with duplicates; verify 10 survivors.
    let mut to_del: Vec<Vec<u8>> = (0..200_000u32)
        .filter(|i| i % 20_000 != 0)
        .map(|i| i.to_be_bytes().to_vec())
        .collect();
    to_del.reverse();
    let mut refs: Vec<&[u8]> = to_del.iter().map(Vec::as_slice).collect();
    let writes_before = s.writes;
    let (after, removed) = delete_batch(&mut s, root, &mut refs).unwrap();
    let writes_used = s.writes - writes_before;
    assert_eq!(removed, 199_990);
    assert!(writes_used < 60, "expected single-pass batched delete, used {writes_used} writes");
    let left: Vec<_> = RangeIter::new(&s, after, Bound::Unbounded, Bound::Unbounded)
        .unwrap()
        .map(|p| p.unwrap().0)
        .collect();
    let expected: Vec<_> = (0..200_000u32)
        .filter(|i| i % 20_000 == 0)
        .map(|i| i.to_be_bytes().to_vec())
        .collect();
    assert_eq!(left, expected);
}
