use super::*;
use pgarbor_common::RowHeader;
use pgarbor_storage::{Container, CreateOptions, MemVfs, SyncMode, TreeSnapshot};
use std::cmp::Ordering;
use std::ops::Bound;
use std::path::Path;
use std::sync::Arc;

fn container() -> Container {
    let opts = CreateOptions { sync: SyncMode::Off, page_size: 4096, ..Default::default() };
    Container::create_with(Arc::new(MemVfs::new()), Path::new("t.pga"), &opts).unwrap()
}

fn key(space: u32, n: u32) -> Vec<u8> {
    let mut k = space.to_be_bytes().to_vec();
    k.extend_from_slice(&n.to_be_bytes());
    k
}

fn val(n: u32, tag: u8) -> Vec<u8> {
    let mut v = n.to_be_bytes().to_vec();
    v.push(tag);
    v.extend_from_slice(b"-payload-payload");
    v
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn all(snap: &Snapshot, root: PageId) -> Vec<(Vec<u8>, Vec<u8>)> {
    let t = snap.tree(root).unwrap();
    t.range(Bound::Unbounded, Bound::Unbounded).unwrap().map(|r| r.unwrap()).collect()
}

/// Naive oracle: merge two full scans.
fn naive(snap: &Snapshot, a: PageId, b: PageId) -> BTreeMap<SpaceKind, (u64, u64, u64)> {
    let (xa, xb) = (all(snap, a), all(snap, b));
    let mut out: BTreeMap<SpaceKind, (u64, u64, u64)> = BTreeMap::new();
    let (mut i, mut j) = (0, 0);
    while i < xa.len() || j < xb.len() {
        let ord = if i >= xa.len() {
            Ordering::Greater
        } else if j >= xb.len() {
            Ordering::Less
        } else {
            xa[i].0.cmp(&xb[j].0)
        };
        match ord {
            Ordering::Less => {
                out.entry(SpaceKind::of_key(&xa[i].0)).or_default().0 += 1;
                i += 1;
            }
            Ordering::Greater => {
                out.entry(SpaceKind::of_key(&xb[j].0)).or_default().1 += 1;
                j += 1;
            }
            Ordering::Equal => {
                if xa[i].1 != xb[j].1 {
                    out.entry(SpaceKind::of_key(&xa[i].0)).or_default().2 += 1;
                }
                i += 1;
                j += 1;
            }
        }
    }
    out
}

fn as_counts(spaces: &[SpaceDiff]) -> BTreeMap<SpaceKind, (u64, u64, u64)> {
    spaces.iter().map(|d| (d.space, (d.only_in_a, d.only_in_b, d.changed))).collect()
}

fn build(c: &Container, keys: &[(Vec<u8>, Vec<u8>)]) -> PageId {
    let mut txn = c.begin_write().unwrap();
    let mut root = PageId::NONE;
    for (k, v) in keys {
        root = txn.put(root, k, v).unwrap().root;
    }
    txn.commit().unwrap();
    root
}

fn base_keys() -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut v = Vec::new();
    for n in 0..500 {
        v.push((key(1, n), val(n, 0)));
    }
    for n in 0..2500 {
        v.push((key(16384, n), val(n, 0)));
    }
    for n in 0..2000 {
        v.push((key(16385, n), val(n, 0)));
    }
    v
}

#[test]
fn space_classification() {
    assert_eq!(SpaceKind::of_key(&key(1, 7)), SpaceKind::Catalog);
    assert_eq!(SpaceKind::of_key(&key(2, 7)), SpaceKind::Sequences);
    assert_eq!(SpaceKind::of_key(&key(3, 7)), SpaceKind::BranchMeta);
    assert_eq!(SpaceKind::of_key(&key(16384, 7)), SpaceKind::Relation(16384));
    assert_eq!(SpaceKind::of_key(&key(9, 7)), SpaceKind::Other(9));
    assert_eq!(SpaceKind::of_key(b"ab"), SpaceKind::Other(0));
}

#[test]
fn fork_with_known_edits() {
    let c = container();
    let base = build(&c, &base_keys());
    let mut txn = c.begin_write().unwrap();
    let mut f = base;
    for n in [10u32, 1000, 2000] {
        f = txn.put(f, &key(16384, n), &val(n, 1)).unwrap().root;
    }
    f = txn.put(f, &key(16385, 5000), b"new1").unwrap().root;
    f = txn.put(f, &key(1, 9999), b"new2").unwrap().root;
    f = txn.delete(f, &key(16385, 3)).unwrap().root;
    txn.commit().unwrap();
    let snap = c.snapshot();
    let (spaces, truncated) = diff_trees(&snap, base, f, &CompareOptions::default()).unwrap();
    assert!(!truncated);
    assert_eq!(spaces.len(), 3);
    assert_eq!(spaces[0].space, SpaceKind::Catalog);
    assert_eq!((spaces[0].only_in_a, spaces[0].only_in_b, spaces[0].changed), (0, 1, 0));
    assert_eq!(spaces[1].space, SpaceKind::Relation(16384));
    assert_eq!((spaces[1].only_in_a, spaces[1].only_in_b, spaces[1].changed), (0, 0, 3));
    assert_eq!(spaces[1].samples.len(), 3);
    assert_eq!(spaces[1].samples[0].change, "changed");
    assert_eq!(spaces[1].samples[0].key_hex, "000040000000000a");
    assert_eq!(spaces[2].space, SpaceKind::Relation(16385));
    assert_eq!((spaces[2].only_in_a, spaces[2].only_in_b, spaces[2].changed), (1, 1, 0));
    assert_eq!(as_counts(&spaces), naive(&snap, base, f));
}

#[test]
fn identical_and_empty() {
    let c = container();
    let base = build(&c, &base_keys());
    let snap = c.snapshot();
    let (s, t) = diff_trees(&snap, base, base, &CompareOptions::default()).unwrap();
    assert!(s.is_empty() && !t);
    let (s, t) = diff_trees(&snap, PageId::NONE, PageId::NONE, &CompareOptions::default()).unwrap();
    assert!(s.is_empty() && !t);
    let (s, _) = diff_trees(&snap, PageId::NONE, base, &CompareOptions::default()).unwrap();
    assert_eq!(as_counts(&s), naive(&snap, PageId::NONE, base));
    assert_eq!(s.iter().map(|d| d.only_in_b).sum::<u64>(), 5000);
    let (s, _) = diff_trees(&snap, base, PageId::NONE, &CompareOptions::default()).unwrap();
    assert_eq!(s.iter().map(|d| d.only_in_a).sum::<u64>(), 5000);
}

#[test]
fn truncation_limits_counts_and_samples() {
    let c = container();
    let base = build(&c, &base_keys());
    let snap = c.snapshot();
    let opts = CompareOptions { max_differences: 10, samples_per_space: 2, include_pages: false };
    let (s, t) = diff_trees(&snap, PageId::NONE, base, &opts).unwrap();
    assert!(t);
    assert_eq!(s.iter().map(|d| d.only_in_b).sum::<u64>(), 10);
    assert!(s.iter().all(|d| d.samples.len() <= 2));
    // Exactly max differences is not truncated.
    let opts = CompareOptions { max_differences: 5000, samples_per_space: 0, include_pages: false };
    let (s, t) = diff_trees(&snap, PageId::NONE, base, &opts).unwrap();
    assert!(!t);
    assert_eq!(s.iter().map(|d| d.only_in_b).sum::<u64>(), 5000);
}

#[test]
fn overflow_values() {
    let c = container();
    let big1 = vec![7u8; 20_000];
    let mut big2 = big1.clone();
    big2[19_999] = 8;
    let mut items: Vec<(Vec<u8>, Vec<u8>)> = (0..200).map(|n| (key(16384, n), val(n, 0))).collect();
    items.push((key(16384, 1000), big1.clone()));
    items.push((key(16384, 1001), big1.clone()));
    let base = build(&c, &items);
    let mut txn = c.begin_write().unwrap();
    let mut f = txn.put(base, &key(16384, 1001), &big2).unwrap().root;
    f = txn.put(f, &key(16384, 5), b"x").unwrap().root;
    txn.commit().unwrap();
    let snap = c.snapshot();
    let (s, _) = diff_trees(&snap, base, f, &CompareOptions::default()).unwrap();
    assert_eq!(as_counts(&s), naive(&snap, base, f));
    assert_eq!(s[0].changed, 2);
}

#[test]
fn changed_keys_are_those_of_the_range() {
    let c = container();
    let keys = base_keys();
    let old = build(&c, &keys);
    let before = c.snapshot().tree(old).unwrap();
    let mut w = c.begin_write().unwrap();
    let new = {
        let mut root = old;
        for n in [3u32, 40, 9000] {
            root = w.put(root, &key(16384, n), &val(n, 9)).unwrap().root;
            root = w.put(root, &key(16385, n), &val(n, 9)).unwrap().root;
        }
        w.delete(root, &key(16384, 41)).unwrap().root
    };
    w.commit().unwrap();
    let after = c.snapshot().tree(new).unwrap();
    let (lower, upper) = (16384u32.to_be_bytes(), 16385u32.to_be_bytes());
    let mut expected: Vec<Vec<u8>> = Vec::new();
    let read = |t: &TreeSnapshot, k: &[u8]| pgarbor_common::KvRead::get(t, k).unwrap();
    let mut candidates: Vec<Vec<u8>> = keys.iter().map(|(k, _)| k.clone()).chain([3, 40, 9000].map(|n| key(16384, n))).collect();
    candidates.sort();
    candidates.dedup();
    for k in candidates {
        if k.starts_with(&lower) && read(&before, &k) != read(&after, &k) {
            expected.push(k);
        }
    }
    assert!(!expected.is_empty());
    assert_eq!(changed_keys(&before, &after, &lower, Some(&upper)).unwrap(), expected);
    assert!(changed_keys(&after, &after, &lower, Some(&upper)).unwrap().is_empty());
}

#[test]
fn rows_compare_by_content_and_not_by_version() {
    let c = container();
    let row = |xmin: u64, slot: u64, tuple: &[u8]| {
        let mut value = Vec::new();
        RowHeader::new(xmin, 1, slot).encode(1, &mut value);
        value.extend_from_slice(tuple);
        value
    };
    let big = |last: u8| [vec![1u8; 20_000], vec![last]].concat();
    let counter = pgarbor_common::rowver::slot_counter_key(16384);
    let base = build(&c, &[
        (counter.clone(), 2000u64.to_be_bytes().to_vec()),
        // A row from before headers existed.
        (key(16384, 1), b"\x01same".to_vec()),
        (key(16384, 2), row(5, 2, b"\x01old")),
        (key(16384, 3), row(5, 3, &big(1))),
        (key(16384, 4), row(5, 4, &big(1))),
    ]);
    let mut txn = c.begin_write().unwrap();
    let mut f = txn.put(base, &counter, &3000u64.to_be_bytes()).unwrap().root;
    for (n, value) in [
        (1, row(900, 77, b"\x01same")),
        (2, row(5, 2, b"\x01new")),
        (3, row(1 << 40, 1 << 30, &big(1))),
        (4, row(900, 78, &big(2))),
    ] {
        f = txn.put(f, &key(16384, n), &value).unwrap().root;
    }
    txn.commit().unwrap();
    let (s, _) = diff_trees(&c.snapshot(), base, f, &CompareOptions::default()).unwrap();
    assert_eq!(s.len(), 1);
    assert_eq!((s[0].space, s[0].changed), (SpaceKind::Relation(16384), 2));
}

#[test]
fn randomized_matches_naive_scan() {
    let mut rng = Rng(0x9e3779b97f4a7c15);
    for case in 0..20u32 {
        let c = container();
        let n = 50 + rng.below(3000) as u32;
        let spaces = [1u32, 2, 16384, 16385, 20000];
        let mut items = Vec::new();
        for i in 0..n {
            let sp = spaces[rng.below(spaces.len() as u64) as usize];
            items.push((key(sp, rng.below(4000) as u32), val(i, 0)));
        }
        let base = build(&c, &items);
        let mut txn = c.begin_write().unwrap();
        let mut f = base;
        let edits = rng.below(200);
        for e in 0..edits {
            let sp = spaces[rng.below(spaces.len() as u64) as usize];
            let k = key(sp, rng.below(4500) as u32);
            match rng.below(3) {
                0 => f = txn.delete(f, &k).unwrap().root,
                _ => f = txn.put(f, &k, &val(e as u32, 9)).unwrap().root,
            }
        }
        txn.commit().unwrap();
        let snap = c.snapshot();
        let (got, t) = diff_trees(&snap, base, f, &CompareOptions::default()).unwrap();
        assert!(!t);
        assert_eq!(as_counts(&got), naive(&snap, base, f), "case {case}");
        let (back, _) = diff_trees(&snap, f, base, &CompareOptions::default()).unwrap();
        let flipped: BTreeMap<_, _> = as_counts(&back).into_iter().map(|(k, (a, b, c))| (k, (b, a, c))).collect();
        assert_eq!(as_counts(&got), flipped, "case {case} (reversed)");
    }
}
