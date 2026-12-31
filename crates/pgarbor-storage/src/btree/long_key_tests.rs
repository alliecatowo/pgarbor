use super::*;
use crate::btree::insert::tests::MemSink;
use std::collections::BTreeMap;

const PS: u32 = 4096;

/// Keys around the limit: short ones, long ones, and groups that share the start of their stand-ins.
fn keys() -> Vec<Vec<u8>> {
    let shared = shared_len(PS);
    let mut keys = vec![b"a".to_vec(), vec![5; shared - 1], vec![9; 3]];
    for fill in [3u8, 5, 0xff] {
        for len in [shared, shared + 1, max_key_len(PS), max_key_len(PS) + 1, 3 * max_key_len(PS), 40_000] {
            for tail in [0u8, 1, 0x80, 0xff] {
                let mut key = vec![fill; len];
                key.push(tail);
                keys.push(key);
            }
        }
    }
    keys
}

fn scan(sink: &MemSink, root: PageId, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Vec<Pair> {
    KeyIter::new(sink, root, lower, upper).expect("scan").collect::<Result<_>>().expect("pairs")
}

fn scan_rev(sink: &MemSink, root: PageId, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Vec<Pair> {
    RevKeyIter::new(sink, root, lower, upper).expect("scan_rev").collect::<Result<_>>().expect("pairs")
}

fn check(sink: &MemSink, root: PageId, model: &BTreeMap<Vec<u8>, Vec<u8>>) {
    let expected_all: Vec<(&[u8], &[u8])> = model.iter().map(|(k, v)| (k.as_slice(), v.as_slice())).collect();
    let got_all = scan(sink, root, Bound::Unbounded, Bound::Unbounded);
    assert!(got_all.iter().map(|(k, v)| (k.as_slice(), v.as_slice())).eq(expected_all.iter().copied()));
    let got_all_rev = scan_rev(sink, root, Bound::Unbounded, Bound::Unbounded);
    assert!(got_all_rev.iter().map(|(k, v)| (k.as_slice(), v.as_slice())).eq(expected_all.iter().rev().copied()));
    let all_keys = keys();
    for low in all_keys.iter().step_by(5) {
        assert_eq!(get(sink, root, low).expect("get").as_deref(), model.get(low).map(Vec::as_slice));
        for high in all_keys.iter().step_by(7).filter(|high| *high > low) {
            for (lower, upper) in [
                (Bound::Included(low.as_slice()), Bound::Excluded(high.as_slice())),
                (Bound::Excluded(low.as_slice()), Bound::Included(high.as_slice())),
                (Bound::Included(high.as_slice()), Bound::Included(low.as_slice())),
            ] {
                let expected: Vec<(&[u8], &[u8])> = match (lower, upper) {
                    (Bound::Included(a) | Bound::Excluded(a), Bound::Included(b) | Bound::Excluded(b)) if a > b => Vec::new(),
                    _ => model.range::<[u8], _>((lower, upper)).map(|(k, v)| (k.as_slice(), v.as_slice())).collect(),
                };
                let got = scan(sink, root, lower, upper);
                assert!(
                    got.iter().map(|(k, v)| (k.as_slice(), v.as_slice())).eq(expected.iter().copied()),
                    "{} to {} bytes",
                    low.len(),
                    high.len(),
                );
                let got_rev = scan_rev(sink, root, lower, upper);
                assert!(
                    got_rev.iter().map(|(k, v)| (k.as_slice(), v.as_slice())).eq(expected.iter().rev().copied()),
                    "rev {} to {} bytes",
                    low.len(),
                    high.len(),
                );
            }
        }
    }
}

#[test]
fn long_keys_read_back_in_order() {
    let mut sink = MemSink::new(PS);
    let mut root = PageId::NONE;
    let mut model = BTreeMap::new();
    let mut long = false;
    for (i, key) in keys().into_iter().enumerate() {
        root = put(&mut sink, root, &key, &vec![i as u8; i * 40], &mut long).expect("put").root;
        model.insert(key, vec![i as u8; i * 40]);
    }
    assert!(long);
    check(&sink, root, &model);
    for key in keys().iter().step_by(3) {
        let gone = delete(&mut sink, root, key).expect("delete");
        assert_eq!(gone.existed, model.remove(key).is_some());
        root = gone.root;
    }
    check(&sink, root, &model);
    let (low, high) = (vec![5; 2 * max_key_len(PS)], vec![0xff; 2 * max_key_len(PS)]);
    let gone = delete_range(&mut sink, root, Bound::Included(&low), Bound::Excluded(&high)).expect("delete_range");
    let before = model.len();
    model.retain(|key, _| *key < low || *key >= high);
    assert_eq!(gone.deleted as usize, before - model.len());
    check(&sink, gone.root, &model);
}

#[test]
fn builds_and_batches_take_long_keys() {
    let model: BTreeMap<Vec<u8>, Vec<u8>> = keys().into_iter().map(|key| (key.clone(), key[..1].to_vec())).collect();
    let mut sink = MemSink::new(PS);
    let mut long = false;
    let root = build(&mut sink, &mut model.clone().into_iter().map(Ok), &mut long).expect("build");
    assert!(long);
    check(&sink, root, &model);
    let mut batch = WriteBatch::new();
    let mut changed = model.clone();
    for (i, key) in keys().iter().enumerate() {
        match i % 3 {
            0 => { batch.delete(key); changed.remove(key); }
            1 => { batch.put(key, b"new"); changed.insert(key.clone(), b"new".to_vec()); }
            _ => {}
        }
    }
    let root = apply_batch(&mut sink, root, &batch, &mut long).expect("apply");
    check(&sink, root, &changed);
    let mut unordered = vec![Ok((vec![7; 5000], Vec::new())), Ok((vec![6; 5000], Vec::new()))].into_iter();
    assert!(build(&mut MemSink::new(PS), &mut unordered, &mut long).is_err());
}

/// Counts the pages read from a tree.
struct Counted<'a>(&'a MemSink, std::sync::atomic::AtomicUsize);

impl PageSource for Counted<'_> {
    fn page_size(&self) -> u32 {
        self.0.page_size()
    }
    fn read_page(&self, id: PageId) -> Result<crate::format::page::PageRef> {
        self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.0.read_page(id)
    }
}

#[test]
fn the_first_pair_of_a_group_does_not_load_the_values_of_the_others() {
    let mut sink = MemSink::new(PS);
    let mut root = PageId::NONE;
    let mut long = false;
    let key = |i: u8| [vec![1; shared_len(PS)], vec![i]].concat();
    for i in 0..100 {
        root = put(&mut sink, root, &key(i), &vec![i; 65_536], &mut long).expect("put").root;
    }
    assert!(!long);
    let counted = Counted(&sink, Default::default());
    let first = KeyIter::new(&counted, root, Bound::Unbounded, Bound::Unbounded).expect("scan").next();
    assert!(first.expect("a pair").expect("read").0 == key(0));
    // One value takes 17 pages, all of them 1700.
    let read = counted.1.into_inner();
    assert!(read < 300, "{read} pages read");
}

#[test]
fn the_last_pair_of_a_group_does_not_load_the_values_of_the_others() {
    let mut sink = MemSink::new(PS);
    let mut root = PageId::NONE;
    let mut long = false;
    let key = |i: u8| [vec![1; shared_len(PS)], vec![i]].concat();
    for i in 0..100 {
        root = put(&mut sink, root, &key(i), &vec![i; 65_536], &mut long).expect("put").root;
    }
    assert!(!long);
    let counted = Counted(&sink, Default::default());
    let last = RevKeyIter::new(&counted, root, Bound::Unbounded, Bound::Unbounded).expect("scan_rev").next();
    assert!(last.expect("a pair").expect("read").0 == key(99));
    // One value takes 17 pages, all of them 1700.
    let read = counted.1.into_inner();
    assert!(read < 300, "{read} pages read");
}
