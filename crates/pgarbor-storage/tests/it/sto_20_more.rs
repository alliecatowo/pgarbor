//! Additional STO-20 model tests split from `sto_20.rs`.

use super::{
    apply_op, assert_doctor_clean, check_tree, collect_iter, fresh, fresh_with_page_size,
    key_strategy, publish_and_commit, read_published_root, reopen, value_strategy, Model, Op,
};
use pgarbor_common::{KvRead, PageId};
use pgarbor_storage::{IssueSeverity, PrefixU64Roots, VerifyLevel};
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;
use std::ops::Bound;

// ---------------------------------------------------------------------------------------------
// 4. sequential_append_fill
// ---------------------------------------------------------------------------------------------

#[test]
fn sequential_append_fill() {
    const N: u64 = 100_000;
    let (_vfs, c, _opts) = fresh_with_page_size(8192);
    let mut w = c.begin_write().expect("begin_write");
    let mut root = PageId::NONE;
    let mut key = [0u8; 16];
    for i in 0..N {
        // 16-byte ascending key: big-endian counter followed by constant padding.
        key[..8].copy_from_slice(&i.to_be_bytes());
        key[8..].copy_from_slice(&[0xA5; 8]);
        root = w.put(root, &key, &i.to_le_bytes()).expect("sequential put").root;
    }
    publish_and_commit(w, root);

    let resolver = PrefixU64Roots::new(b"R");
    let rep = c.space_report(&resolver).expect("space_report");
    // The directory is a single small leaf; everything else is the data tree.
    assert!(rep.kinds.leaf >= 2, "expected data leaves plus the directory leaf: {:?}", rep.kinds);
    let data_leaves = rep.kinds.leaf - 1;
    // Leaf encoding (btree/node.rs): 4-byte header + per entry slot(2) + cell overhead(7) + key + value.
    let entry_bytes: u64 = 2 + 7 + 16 + 8;
    let encoded_total = 4 * data_leaves + N * entry_bytes;
    let capacity = u64::from(rep.page_size) - 32; // node_capacity(ps) = ps - 32
    let avg_fill = encoded_total as f64 / (data_leaves * capacity) as f64;
    assert!(
        avg_fill >= 0.90,
        "sequential append leaves only {:.1}% full on average ({} leaves, {} entries)",
        avg_fill * 100.0,
        data_leaves,
        N
    );
    // Content sanity: count, order and values.
    let snap = c.snapshot();
    let t = snap.tree(root).expect("tree");
    let mut n = 0u64;
    let mut prev: Option<Vec<u8>> = None;
    for item in t.scan(Bound::Unbounded, Bound::Unbounded).expect("scan") {
        let (k, v) = item.expect("scan item");
        assert_eq!(v, n.to_le_bytes().to_vec());
        if let Some(p) = &prev {
            assert!(p < &k, "scan out of order");
        }
        prev = Some(k);
        n += 1;
    }
    assert_eq!(n, N);
    drop(t);
    drop(snap);
    assert_doctor_clean(&c);
}

// ---------------------------------------------------------------------------------------------
// 5. delete_all_returns_null_root
// ---------------------------------------------------------------------------------------------

/// Deterministic Fisher-Yates driven by an LCG so the order is reproducible from the proptest seed.
fn shuffled<T>(items: &mut [T], mut seed: u64) {
    for i in (1..items.len()).rev() {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let j = ((seed >> 33) as usize) % (i + 1);
        items.swap(i, j);
    }
}

fn run_delete_all(entries: &[(Vec<u8>, Vec<u8>)], seed: u64, commit_between: bool) -> Result<(), TestCaseError> {
    let (vfs, c, opts) = fresh();
    let mut model = Model::new();
    let mut root = PageId::NONE;
    let mut w = c.begin_write().expect("begin_write");
    for (k, v) in entries {
        apply_op(&mut w, &mut root, &mut model, &Op::Put(k.clone(), v.clone()))?;
    }
    if commit_between {
        publish_and_commit(w, root);
        w = c.begin_write().expect("begin_write");
    }
    let mut keys: Vec<Vec<u8>> = model.keys().cloned().collect();
    shuffled(&mut keys, seed);
    // Deleting an absent key never changes the root.
    let absent = b"zzz-absent".to_vec();
    let r = w.delete(root, &absent).expect("delete absent key");
    prop_assert!(!r.existed);
    prop_assert_eq!(r.root, root);
    for k in &keys {
        apply_op(&mut w, &mut root, &mut model, &Op::Del(k.clone()))?;
        if !model.is_empty() {
            prop_assert!(root != PageId::NONE, "tree with {} keys left has the null root", model.len());
        }
    }
    prop_assert_eq!(root, PageId::NONE, "deleting every key must return the null root");
    let r = w.delete(root, &absent).expect("delete from empty tree");
    prop_assert!(!r.existed);
    prop_assert_eq!(r.root, PageId::NONE);
    prop_assert_eq!(collect_iter(w.scan(root, Bound::Unbounded, Bound::Unbounded).expect("scan")).len(), 0);
    publish_and_commit(w, root);
    assert_doctor_clean(&c);
    c.close().expect("close");

    let c2 = reopen(&vfs, &opts);
    let root2 = read_published_root(&c2);
    prop_assert_eq!(root2, PageId::NONE);
    {
        let snap = c2.snapshot();
        let t = snap.tree(root2).expect("null tree");
        check_tree(&t, &Model::new(), &[b"a".to_vec()])?;
    }
    assert_doctor_clean(&c2);
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn delete_all_returns_null_root(
        entries in prop::collection::vec((key_strategy(), value_strategy()), 1..400),
        seed in any::<u64>(),
        commit_between in any::<bool>(),
    ) {
        run_delete_all(&entries, seed, commit_between)?;
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    #[ignore = "heavy: 256 cases of up to 3000 entries"]
    fn delete_all_returns_null_root_heavy(
        entries in prop::collection::vec((key_strategy(), value_strategy()), 1..3000),
        seed in any::<u64>(),
        commit_between in any::<bool>(),
    ) {
        run_delete_all(&entries, seed, commit_between)?;
    }
}

// ---------------------------------------------------------------------------------------------
// 6. doctor_clean (dedicated multi-commit scenario; every other test also ends with a Full verify)
// ---------------------------------------------------------------------------------------------

#[test]
fn doctor_clean() {
    let (vfs, c, opts) = fresh();
    let probes: Vec<Vec<u8>> = vec![b"a".to_vec(), b"abc".to_vec(), Vec::new()];
    let mut model = Model::new();
    let mut root = PageId::NONE;
    let mut seed = 12345u64;
    let mut next = move || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 33) as usize
    };

    assert_doctor_clean(&c); // empty container
    for round in 0..8usize {
        let mut w = c.begin_write().expect("begin_write");
        for _ in 0..300 {
            let klen = next() % 6;
            let key: Vec<u8> = (0..klen).map(|_| 97 + (next() % 3) as u8).collect();
            let op = if next() % 4 == 0 {
                Op::Del(key)
            } else {
                let vlen = match next() % 8 {
                    0 => 1000 + next() % 5000, // overflow chains
                    1..=3 => next() % 600,
                    _ => next() % 40,
                };
                Op::Put(key, vec![(round as u8).wrapping_add(vlen as u8); vlen])
            };
            apply_op(&mut w, &mut root, &mut model, &op).expect("apply op");
        }
        // Overwrite a few values, flipping between overflow and inline representations.
        for k in model.keys().take(5).cloned().collect::<Vec<_>>() {
            let big = round % 2 == 0;
            let v = vec![7u8; if big { 4000 } else { 3 }];
            apply_op(&mut w, &mut root, &mut model, &Op::Put(k, v)).expect("apply overwrite");
        }
        publish_and_commit(w, root);
        assert_doctor_clean(&c);
        let rep = c.verify(&PrefixU64Roots::new(b"R"), VerifyLevel::Roots).expect("verify Roots");
        assert!(!rep.issues.iter().any(|i| matches!(i.severity, IssueSeverity::Error)));
        let snap = c.snapshot();
        let t = snap.tree(root).expect("tree");
        check_tree(&t, &model, &probes).expect("model matches after commit");
    }

    // Delete everything, verify, reopen, verify.
    let mut w = c.begin_write().expect("begin_write");
    for k in model.keys().cloned().collect::<Vec<_>>() {
        let r = w.delete(root, &k).expect("delete");
        assert!(r.existed);
        root = r.root;
    }
    assert_eq!(root, PageId::NONE);
    publish_and_commit(w, root);
    assert_doctor_clean(&c);
    c.close().expect("close");
    let c2 = reopen(&vfs, &opts);
    assert_doctor_clean(&c2);
}
