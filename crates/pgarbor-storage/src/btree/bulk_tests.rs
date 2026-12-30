use super::*;
use crate::pager::PageSource;
use crate::btree::node::decode_node;
use crate::btree::read::{get, RangeIter};
use crate::format::consts::{payload_capacity, PageKind};
use crate::format::page::{Page, PageRef};
use pgarbor_common::{CommitSeq, SqlState};
use std::collections::{BTreeMap, HashMap};
use std::ops::Bound;
use std::sync::Arc;

/// Minimal in-memory sink: every allocated page is private.
struct MemSink {
    page_size: u32,
    next: u64,
    pages: HashMap<u64, Arc<Page>>,
}

impl MemSink {
    fn new(page_size: u32) -> MemSink {
        MemSink { page_size, next: 1, pages: HashMap::new() }
    }
}

impl PageSource for MemSink {
    fn page_size(&self) -> u32 {
        self.page_size
    }
    fn read_page(&self, id: PageId) -> Result<PageRef> {
        match self.pages.get(&id.0) {
            Some(p) => Ok(Arc::clone(p)),
            None => Err(error::page_out_of_range(id, self.next - 1)),
        }
    }
}

impl PageSink for MemSink {
    fn alloc_page(&mut self) -> Result<PageId> {
        let id = self.next;
        self.next += 1;
        Ok(PageId(id))
    }
    fn write_page(&mut self, id: PageId, kind: PageKind, payload: Vec<u8>) -> Result<()> {
        if id.is_none() || id.0 >= self.next || payload.len() > payload_capacity(self.page_size) {
            return Err(PgError::internal("test sink rejected a write"));
        }
        self.pages.insert(id.0, Arc::new(Page { id, kind, commit_seq: CommitSeq(0), payload }));
        Ok(())
    }
    fn is_private(&self, id: PageId) -> bool {
        self.pages.contains_key(&id.0)
    }
    fn release_page(&mut self, id: PageId) -> Result<()> {
        self.pages.remove(&id.0);
        Ok(())
    }
}

fn items(n: usize, vlen: usize) -> Vec<(Vec<u8>, Vec<u8>)> {
    (0..n).map(|i| (format!("key{i:08}").into_bytes(), vec![(i % 251) as u8; vlen])).collect()
}

fn build(sink: &mut MemSink, data: &[(Vec<u8>, Vec<u8>)]) -> Result<PageId> {
    let mut it = data
        .iter()
        .map(|(k, v)| -> Result<(Vec<u8>, Vec<u8>)> { Ok((k.clone(), v.clone())) });
    build_from_sorted(sink, &mut it)
}

fn scan(sink: &MemSink, root: PageId) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    RangeIter::new(sink, root, Bound::Unbounded, Bound::Unbounded)?.collect()
}

fn root_level(sink: &MemSink, root: PageId) -> Result<u16> {
    let page = sink.read_page(root)?;
    match decode_node(&page)? {
        Node::Leaf(_) => Ok(0),
        Node::Internal(n) => Ok(n.level),
    }
}

/// Structural invariant walk: node levels, routing bounds, sorted keys, no empty or
/// single-child internal nodes. Returns the encoded length of every leaf, in key order.
fn check_node(
    sink: &MemSink,
    id: PageId,
    level: u16,
    lo: Option<&[u8]>,
    hi: Option<&[u8]>,
    leaf_lens: &mut Vec<usize>,
) -> Result<usize> {
    let page = sink.read_page(id)?;
    match decode_node(&page)? {
        Node::Leaf(leaf) => {
            if level != 0 {
                return Err(PgError::internal(format!("leaf found at level {level}")));
            }
            let mut prev: Option<&[u8]> = None;
            for e in &leaf.entries {
                let k = e.key.as_slice();
                if prev.is_some_and(|p| k <= p)
                    || lo.is_some_and(|l| k < l)
                    || hi.is_some_and(|h| k >= h)
                {
                    return Err(PgError::internal("leaf key violates ordering or routing bounds"));
                }
                prev = Some(k);
            }
            leaf_lens.push(leaf.encoded_len());
            Ok(leaf.entries.len())
        }
        Node::Internal(node) => {
            if level == 0 || node.level != level {
                return Err(PgError::internal("internal node level mismatch"));
            }
            if node.entries.is_empty() {
                return Err(PgError::internal("internal node without separators"));
            }
            let mut total = 0;
            for i in 0..node.num_children() {
                let child_lo = if i == 0 { lo } else { Some(node.entries[i - 1].key.as_slice()) };
                let child_hi = if i == node.entries.len() { hi } else { Some(node.entries[i].key.as_slice()) };
                total += check_node(sink, node.child_at(i), level - 1, child_lo, child_hi, leaf_lens)?;
            }
            Ok(total)
        }
    }
}

fn check_tree(sink: &MemSink, root: PageId) -> Result<Vec<usize>> {
    let mut leaf_lens = Vec::new();
    if root.is_none() {
        return Ok(leaf_lens);
    }
    let level = root_level(sink, root)?;
    check_node(sink, root, level, None, None, &mut leaf_lens)?;
    Ok(leaf_lens)
}

fn assert_built(sink: &MemSink, root: PageId, expected: &[(Vec<u8>, Vec<u8>)]) {
    let got = scan(sink, root).expect("scan");
    assert_eq!(got.len(), expected.len());
    assert!(got == expected, "scan differs from input");
    let leaf_lens = check_tree(sink, root).expect("invariants");
    let cap = node_capacity(sink.page_size);
    if leaf_lens.len() > 1 {
        for len in &leaf_lens {
            assert!(len * 2 >= cap, "leaf {len} bytes is under half of capacity {cap}");
        }
    }
}

#[test]
fn build_zero_items_gives_none() {
    let mut sink = MemSink::new(8192);
    let root = build(&mut sink, &[]).unwrap();
    assert!(root.is_none());
    assert!(scan(&sink, root).unwrap().is_empty());
}

#[test]
fn build_one_item() {
    let mut sink = MemSink::new(8192);
    let data = items(1, 4);
    let root = build(&mut sink, &data).unwrap();
    assert_built(&sink, root, &data);
    assert_eq!(get(&sink, root, b"key00000000").unwrap(), Some(vec![0u8; 4]));
}

#[test]
fn build_thousand_items() {
    for ps in [4096u32, 8192] {
        let mut sink = MemSink::new(ps);
        let data = items(1000, 16);
        let root = build(&mut sink, &data).unwrap();
        assert_built(&sink, root, &data);
        assert_eq!(get(&sink, root, b"key00000999").unwrap(), Some(vec![(999 % 251) as u8; 16]));
        assert!(get(&sink, root, b"key00001000").unwrap().is_none());
    }
}

#[test]
fn build_hundred_thousand_items() {
    let mut sink = MemSink::new(8192);
    let data = items(100_000, 16);
    let root = build(&mut sink, &data).unwrap();
    assert!(root_level(&sink, root).unwrap() >= 1);
    assert_built(&sink, root, &data);
}

#[test]
fn build_with_overflow_values() {
    let mut sink = MemSink::new(4096);
    let data: Vec<(Vec<u8>, Vec<u8>)> = (0..50usize)
        .map(|i| (format!("big{i:04}").into_bytes(), vec![(i % 7) as u8; 3000 + i * 13]))
        .collect();
    let root = build(&mut sink, &data).unwrap();
    assert_built(&sink, root, &data);
}

#[test]
fn build_rejects_unsorted_keys() {
    let mut sink = MemSink::new(8192);
    let data = vec![(b"b".to_vec(), b"1".to_vec()), (b"a".to_vec(), b"2".to_vec())];
    let err = build(&mut sink, &data).unwrap_err();
    assert_eq!(err.message, "bulk build input keys are not strictly ascending");
    let dup = vec![(b"a".to_vec(), b"1".to_vec()), (b"a".to_vec(), b"2".to_vec())];
    assert!(build(&mut sink, &dup).is_err());
}

#[test]
fn build_rejects_long_key() {
    let mut sink = MemSink::new(8192);
    let long = vec![b'x'; max_stored_key_len(8192) + 1];
    let err = build(&mut sink, &[(long, b"v".to_vec())]).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::PROGRAM_LIMIT_EXCEEDED);
}

#[test]
fn apply_batch_fast_path_matches_model() {
    let mut sink = MemSink::new(8192);
    let mut batch = WriteBatch::new();
    let mut model = BTreeMap::new();
    for i in (0..3000usize).rev() {
        let k = format!("k{i:06}").into_bytes();
        let v = vec![(i % 200) as u8; 1 + i % 40];
        batch.put(&k, &v);
        model.insert(k, v);
    }
    let root = apply_batch(&mut sink, PageId::NONE, &batch).unwrap();
    let expected: Vec<_> = model.into_iter().collect();
    assert_eq!(scan(&sink, root).unwrap(), expected);
    check_tree(&sink, root).unwrap();
}

#[test]
fn apply_batch_mixed_ops_match_model() {
    let mut sink = MemSink::new(4096);
    let base = items(2000, 8);
    let root = build(&mut sink, &base).unwrap();
    let mut model: BTreeMap<Vec<u8>, Vec<u8>> = base.iter().cloned().collect();
    let mut batch = WriteBatch::new();
    for i in (0..3000usize).step_by(3) {
        let k = format!("key{i:08}").into_bytes();
        batch.put(&k, b"replacement-value-0123456789");
        model.insert(k, b"replacement-value-0123456789".to_vec());
    }
    for i in (0..2000usize).step_by(7) {
        let k = format!("key{i:08}").into_bytes();
        batch.delete(&k);
        model.remove(&k);
    }
    let big = vec![9u8; 5000];
    batch.put(b"key00000005", &big);
    model.insert(b"key00000005".to_vec(), big.clone());
    let new_root = apply_batch(&mut sink, root, &batch).unwrap();
    let expected: Vec<_> = model.into_iter().collect();
    assert_eq!(scan(&sink, new_root).unwrap(), expected);
}

#[test]
fn apply_batch_equals_one_by_one() {
    let mut sink = MemSink::new(4096);
    let base = items(500, 12);
    let root = build(&mut sink, &base).unwrap();
    let mut batch = WriteBatch::new();
    batch.delete(b"key00000010");
    batch.put(b"key00000011", b"changed");
    batch.put(b"zzz", b"tail");
    batch.delete(b"nonexistent");
    let batched = apply_batch(&mut sink, root, &batch).unwrap();
    let mut seq = root;
    for (k, v) in batch.iter() {
        seq = match v {
            Some(v) => put(&mut sink, seq, k, v).unwrap().root,
            None => crate::btree::delete::delete(&mut sink, seq, k).unwrap().root,
        };
    }
    assert_eq!(scan(&sink, batched).unwrap(), scan(&sink, seq).unwrap());
}

#[test]
fn apply_batch_empty_batch_returns_root() {
    let mut sink = MemSink::new(8192);
    let root = build(&mut sink, &items(10, 2)).unwrap();
    assert_eq!(apply_batch(&mut sink, root, &WriteBatch::new()).unwrap(), root);
    assert!(apply_batch(&mut sink, PageId::NONE, &WriteBatch::new()).unwrap().is_none());
}

#[test]
fn apply_batch_in_one_walk_matches_model() {
    // Long keys make deep trees with few keys to a node.
    for (ps, pad) in [(4096u32, 0usize), (8192, 0), (4096, 600), (4096, max_stored_key_len(4096) - 11)] {
        let mut sink = MemSink::new(ps);
        let mut model = std::collections::BTreeMap::new();
        let mut root = PageId::NONE;
        let mut seed = 7u64;
        let mut next = move |n: u64| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (seed >> 33) % n
        };
        for round in 0..60 {
            let mut batch = WriteBatch::new();
            // Appends, scattered changes, and runs of deletes that empty whole pages.
            let from = next(20_000);
            for i in 0..next(1500) + 16 {
                let n = match round % 3 {
                    0 => 20_000 + round * 2000 + i,
                    1 => next(20_000),
                    _ => from + i,
                };
                let mut key = format!("key{n:08}").into_bytes();
                key.resize(key.len() + pad, b'x');
                if round % 3 == 2 || next(4) == 0 {
                    batch.delete(&key);
                    model.remove(&key);
                } else {
                    let len = if next(200) == 0 { 6000 } else { next(60) as usize };
                    let value = vec![(n % 251) as u8; len];
                    batch.put(&key, &value);
                    model.insert(key, value);
                }
            }
            root = apply_batch(&mut sink, root, &batch).unwrap();
            check_tree(&sink, root).expect("invariants");
            let got = scan(&sink, root).unwrap();
            assert!(got.iter().map(|(k, v)| (k, v)).eq(model.iter()), "round {round}");
        }
        let mut batch = WriteBatch::new();
        for key in model.keys() {
            batch.delete(key);
        }
        assert!(apply_batch(&mut sink, root, &batch).unwrap().is_none());
    }
}

#[test]
fn apply_batch_right_append_splice_matches_model() {
    for (ps, left_n, right_n) in [
        (4096u32, 300usize, 1000usize),
        (4096u32, 3000usize, 500usize),
        (4096u32, 3000usize, 5000usize),
        (8192u32, 5000usize, 10000usize),
    ] {
        let mut sink = MemSink::new(ps);
        let left_data: Vec<_> = (0..left_n)
            .map(|i| (format!("a{i:08}").into_bytes(), vec![(i % 251) as u8; 16]))
            .collect();
        let root = build(&mut sink, &left_data).unwrap();
        let mut batch = WriteBatch::new();
        let mut expected = left_data;
        for i in 0..right_n {
            let k = format!("b{i:08}").into_bytes();
            let v = vec![(i % 199) as u8; 16];
            batch.put(&k, &v);
            expected.push((k, v));
        }
        let merged = apply_batch(&mut sink, root, &batch).unwrap();
        check_tree(&sink, merged).unwrap();
        assert_eq!(scan(&sink, merged).unwrap(), expected);
    }
}

#[test]
fn fixed_sorted_run_build_splice_and_count_range() {
    for (ps, n) in [(4096u32, 1usize), (4096, 50), (4096, 5000), (8192, 10_000)] {
        let mut bytes = Vec::with_capacity(n * 17);
        for i in 0..n as u32 {
            bytes.extend_from_slice(&16385u32.to_be_bytes());
            bytes.push(0x80);
            bytes.extend_from_slice(&(i ^ 0x8000_0000).to_be_bytes());
            bytes.extend_from_slice(&(i as u64 + 1).to_be_bytes());
        }
        let run = SortedRun::Fixed { key_len: 9, val_len: 8, bytes };
        let mut sink = MemSink::new(ps);
        let root = build_from_sorted_run(&mut sink, &run).unwrap();
        check_tree(&sink, root).unwrap();
        assert_eq!(count_range(&sink, root, &16385u32.to_be_bytes(), &16386u32.to_be_bytes()).unwrap(), n as u64);
        assert_eq!(count_range(&sink, root, &16384u32.to_be_bytes(), &16385u32.to_be_bytes()).unwrap(), 0);
        assert_eq!(count_range(&sink, root, &16386u32.to_be_bytes(), &16387u32.to_be_bytes()).unwrap(), 0);
        let got = scan(&sink, root).unwrap();
        assert_eq!(got.len(), n);
        assert_eq!(got[0].0.as_slice(), run.key_at(0));
        assert_eq!(got[n - 1].1.as_slice(), run.val_at(n - 1));

        // Right-edge splice with a second fixed run.
        let mut tail_bytes = Vec::with_capacity(400 * 17);
        for i in 0..400u32 {
            tail_bytes.extend_from_slice(&16386u32.to_be_bytes());
            tail_bytes.push(0x80);
            tail_bytes.extend_from_slice(&(i ^ 0x8000_0000).to_be_bytes());
            tail_bytes.extend_from_slice(&(i as u64 + 1).to_be_bytes());
        }
        let tail = SortedRun::Fixed { key_len: 9, val_len: 8, bytes: tail_bytes };
        let merged = apply_sorted_run(&mut sink, root, &tail).unwrap();
        check_tree(&sink, merged).unwrap();
        assert_eq!(count_range(&sink, merged, &16385u32.to_be_bytes(), &16386u32.to_be_bytes()).unwrap(), n as u64);
        assert_eq!(count_range(&sink, merged, &16386u32.to_be_bytes(), &16387u32.to_be_bytes()).unwrap(), 400);
        assert_eq!(count_range(&sink, merged, &16385u32.to_be_bytes(), &16387u32.to_be_bytes()).unwrap(), n as u64 + 400);
    }
}

#[test]
fn for_each_range_and_packed_sorted_run() {
    let n = 5000usize;
    let mut key_offsets = Vec::with_capacity(n + 1);
    let mut val_offsets = Vec::with_capacity(n + 1);
    let mut keys = Vec::with_capacity(n * 12);
    let mut vals = Vec::with_capacity(n * 16);
    key_offsets.push(0);
    val_offsets.push(0);
    for i in 0..n as u64 {
        keys.extend_from_slice(&100u32.to_be_bytes());
        keys.extend_from_slice(&(i + 1).to_be_bytes());
        vals.extend_from_slice(format!("val-{i}").as_bytes());
        key_offsets.push(keys.len() as u32);
        val_offsets.push(vals.len() as u32);
    }
    let mut run = SortedRun::Packed { key_offsets, val_offsets, keys, vals };
    assert!(run.validate_strictly_ascending());
    let mut sink = MemSink::new(4096);
    let root = build_from_sorted_run(&mut sink, &run).unwrap();
    check_tree(&sink, root).unwrap();

    let mut seen = 0usize;
    let finished = for_each_range(
        &sink,
        root,
        &100u32.to_be_bytes(),
        &101u32.to_be_bytes(),
        &mut |k, v| {
            assert_eq!(k.len(), 12);
            let expected = format!("val-{seen}");
            assert_eq!(v, expected.as_bytes());
            seen += 1;
            Ok(true)
        },
    )
    .unwrap();
    assert!(finished);
    assert_eq!(seen, n);

    // Early stop returns Ok(false).
    let mut stopped = 0usize;
    let finished = for_each_range(
        &sink,
        root,
        &100u32.to_be_bytes(),
        &101u32.to_be_bytes(),
        &mut |_, _| {
            stopped += 1;
            Ok(stopped < 10)
        },
    )
    .unwrap();
    assert!(!finished);
    assert_eq!(stopped, 10);

    // retain_outside trims Packed run cleanly.
    let mut lo = Vec::new();
    lo.extend_from_slice(&100u32.to_be_bytes());
    lo.extend_from_slice(&10u64.to_be_bytes());
    let mut hi = Vec::new();
    hi.extend_from_slice(&100u32.to_be_bytes());
    hi.extend_from_slice(&20u64.to_be_bytes());
    let removed = run.retain_outside(&lo, &hi);
    assert!(removed > 0);
    assert_eq!(run.len(), n - 10);
    assert!(run.validate_strictly_ascending());
}

#[test]
fn apply_sorted_run_single_leaf_middle_of_tree_and_invariants() {
    use crate::container::options::{CreateOptions, SyncMode};
    use crate::container::Container;
    use crate::io::MemVfs;
    use std::path::Path;
    use std::sync::Arc;

    let make_packed = |relid: u32, start: u64, count: usize, vtag: &str| {
        let mut key_offsets = Vec::with_capacity(count + 1);
        let mut val_offsets = Vec::with_capacity(count + 1);
        let mut keys = Vec::with_capacity(count * 12);
        let mut vals = Vec::with_capacity(count * 24);
        key_offsets.push(0);
        val_offsets.push(0);
        let r = relid.to_be_bytes();
        for i in start..start + count as u64 {
            keys.extend_from_slice(&r);
            keys.extend_from_slice(&i.to_be_bytes());
            vals.extend_from_slice(format!("{vtag}-{i}").as_bytes());
            key_offsets.push(keys.len() as u32);
            val_offsets.push(vals.len() as u32);
        }
        SortedRun::Packed { key_offsets, val_offsets, keys, vals }
    };

    for ps in [4096u32, 8192] {
        let mut sink = MemSink::new(ps);
        let mut model = BTreeMap::new();
        let mut base = Vec::new();
        // Keys strictly before relid 16385.
        for i in 0..300u64 {
            let mut k = 1259u32.to_be_bytes().to_vec();
            k.extend_from_slice(&i.to_be_bytes());
            let v = vec![(i % 251) as u8; 32];
            model.insert(k.clone(), v.clone());
            base.push((k, v));
        }
        // Existing row inside relid 16385 (tests interleaving & overwrite in same leaf).
        let mut k_exist = 16385u32.to_be_bytes().to_vec();
        k_exist.extend_from_slice(&5u64.to_be_bytes());
        model.insert(k_exist.clone(), b"old-5".to_vec());
        base.push((k_exist.clone(), b"old-5".to_vec()));
        // Untouched overflow cell after relid 16385 (forces middle-of-tree & preserves overflow).
        let ovf_key = b"s:ovf:big".to_vec();
        let ovf_val = vec![0xABu8; 5000];
        model.insert(ovf_key.clone(), ovf_val.clone());
        base.push((ovf_key.clone(), ovf_val));
        // Stats sentinel strictly after relid 16385.
        let stats_k = b"s:stats:stamp".to_vec();
        model.insert(stats_k.clone(), b"stamp-0".to_vec());
        base.push((stats_k.clone(), b"stamp-0".to_vec()));

        let root = build(&mut sink, &base).unwrap();
        let run = make_packed(16385, 1, 1500, "row");
        for i in 0..run.len() {
            let (k, v) = run.entry_at(i);
            model.insert(k.to_vec(), v.to_vec());
        }
        let merged = apply_sorted_run(&mut sink, root, &run).unwrap();
        check_tree(&sink, merged).unwrap();
        let expected: Vec<_> = model.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        assert_eq!(scan(&sink, merged).unwrap(), expected);

        // Second run appending within relid 16385 (still < stats_k) triggers parent internal split.
        let run2 = make_packed(16385, 1501, 2000, "more");
        for i in 0..run2.len() {
            let (k, v) = run2.entry_at(i);
            model.insert(k.to_vec(), v.to_vec());
        }
        let merged2 = apply_sorted_run(&mut sink, merged, &run2).unwrap();
        check_tree(&sink, merged2).unwrap();
        let expected2: Vec<_> = model.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        assert_eq!(scan(&sink, merged2).unwrap(), expected2);

        // Run touching the existing overflow key falls back cleanly without corrupting it.
        let mut ovf_run_k = Vec::new();
        ovf_run_k.extend_from_slice(&ovf_key);
        let mut ovf_k_off = vec![0u32];
        let mut ovf_v_off = vec![0u32];
        let mut ovf_vals = Vec::new();
        ovf_vals.extend_from_slice(b"replaced-ovf");
        ovf_k_off.push(ovf_run_k.len() as u32);
        ovf_v_off.push(ovf_vals.len() as u32);
        let ovf_run = SortedRun::Packed {
            key_offsets: ovf_k_off,
            val_offsets: ovf_v_off,
            keys: ovf_run_k,
            vals: ovf_vals,
        };
        let after_ovf = apply_sorted_run(&mut sink, merged2, &ovf_run).unwrap();
        check_tree(&sink, after_ovf).unwrap();
        assert_eq!(get(&sink, after_ovf, &ovf_key).unwrap().as_deref(), Some(&b"replaced-ovf"[..]));
    }

    // Verify CoW snapshot immutability on a real Container.
    let vfs = Arc::new(MemVfs::new());
    let c = Container::create_with(
        vfs,
        Path::new("/cow_bulk.pga"),
        &CreateOptions { page_size: 4096, sync: SyncMode::Off, ..CreateOptions::default() },
    )
    .unwrap();
    let mut w = c.begin_write().unwrap();
    let mut init_batch = WriteBatch::new();
    init_batch.put(b"a:0", b"before");
    init_batch.put(b"s:stats", b"s0");
    let r0 = w.apply(PageId::NONE, &init_batch).unwrap();
    w.set_directory_root(r0);
    w.commit().unwrap();

    let snap0 = c.snapshot();
    let mut w = c.begin_write().unwrap();
    let mut b = WriteBatch::new();
    b.push_sorted_run(make_packed(16385, 1, 800, "cow"));
    let r1 = w.apply(r0, &b).unwrap();
    w.set_directory_root(r1);
    w.commit().unwrap();

    assert_eq!(get(&snap0, snap0.directory_root(), b"a:0").unwrap().as_deref(), Some(&b"before"[..]));
    assert_eq!(get(&snap0, snap0.directory_root(), b"s:stats").unwrap().as_deref(), Some(&b"s0"[..]));
    assert!(get(&snap0, snap0.directory_root(), &[16385u32.to_be_bytes().as_slice(), 1u64.to_be_bytes().as_slice()].concat()).unwrap().is_none());
    let snap1 = c.snapshot();
    assert_eq!(get(&snap1, snap1.directory_root(), &[16385u32.to_be_bytes().as_slice(), 800u64.to_be_bytes().as_slice()].concat()).unwrap().as_deref(), Some(&b"cow-800"[..]));

    // Non-ascending Packed run rejected cleanly.
    let bad = SortedRun::Packed {
        key_offsets: vec![0, 1, 2],
        val_offsets: vec![0, 1, 2],
        keys: b"ba".to_vec(),
        vals: b"12".to_vec(),
    };
    assert!(build_from_sorted_run(&mut MemSink::new(4096), &bad).is_err());
    let bad_off = SortedRun::Packed {
        key_offsets: vec![0, 2, 1],
        val_offsets: vec![0, 1, 2],
        keys: b"ab".to_vec(),
        vals: b"12".to_vec(),
    };
    assert!(build_from_sorted_run(&mut MemSink::new(4096), &bad_off).is_err());
    // Duplicate key rejected cleanly in single-leaf path.
    let dup = SortedRun::Packed {
        key_offsets: vec![0, 1, 2],
        val_offsets: vec![0, 1, 2],
        keys: b"mm".to_vec(),
        vals: b"12".to_vec(),
    };
    let mut s = MemSink::new(4096);
    let root = build(&mut s, &[(b"a".to_vec(), b"1".to_vec()), (b"z".to_vec(), b"9".to_vec())]).unwrap();
    assert!(try_apply_run_single_leaf(&mut s, root, &dup).is_err());
}
