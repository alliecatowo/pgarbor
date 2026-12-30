use super::*;

#[test]
fn cut_keeps_every_run_within_a_page() {
    let sizes = vec![500; 100];
    for (skip, pack_left) in [(0, false), (0, true), (1, false), (1, true)] {
        let runs = cut(&sizes, 16, 4096, skip, pack_left);
        let mut next = 0;
        for run in &runs {
            assert_eq!(run.start, next);
            assert!(16 + sizes[run.clone()].iter().sum::<usize>() <= node_capacity(4096));
            next = run.end + skip;
        }
        assert_eq!(runs.last().map(|r| r.end), Some(100));
    }
}

#[test]
fn apply_sorted_fast_path_matches_model_on_multilevel_tree() {
    use crate::btree::read::get;
    use crate::container::Container;
    use crate::container::options::{CreateOptions, SyncMode};
    use crate::io::MemVfs;
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::Arc;

    let vfs = Arc::new(MemVfs::new());
    let opts = CreateOptions { page_size: 4096, sync: SyncMode::Off, ..CreateOptions::default() };
    let c = Container::create_with(vfs, Path::new("/apply_fast.pga"), &opts).unwrap();
    let mut w = c.begin_write().unwrap();
    let mut model = BTreeMap::new();
    let mut root = PageId::NONE;
    for i in 0..800u32 {
        let k = format!("key-{i:05}").into_bytes();
        let v = format!("val-{i:05}-padding-bytes").into_bytes();
        root = w.put(root, &k, &v).unwrap().root;
        model.insert(k, v);
    }

    // Single-op no-op must return the exact same root PageId.
    let same_k = b"key-00400";
    let same_v = b"val-00400-padding-bytes";
    let noop_root = apply_sorted(&mut w, root, &[(same_k.as_slice(), Some(same_v.as_slice()))]).unwrap();
    assert_eq!(noop_root, root);

    // Single-op inline update (fast path) and small same-leaf batch.
    let upd_k = b"key-00400".to_vec();
    let upd_v = b"val-00400-UPDATED".to_vec();
    root = apply_sorted(&mut w, root, &[(upd_k.as_slice(), Some(upd_v.as_slice()))]).unwrap();
    model.insert(upd_k, upd_v);

    let batch: Vec<(Vec<u8>, Option<Vec<u8>>)> = vec![
        (b"key-00401".to_vec(), Some(b"new-401".to_vec())),
        (b"key-00402".to_vec(), None),
        (b"key-00402a".to_vec(), Some(b"inserted-402a".to_vec())),
        (b"key-00403".to_vec(), Some(b"new-403".to_vec())),
    ];
    let ops: Vec<Op<'_>> = batch.iter().map(|(k, v)| (k.as_slice(), v.as_deref())).collect();
    root = apply_sorted(&mut w, root, &ops).unwrap();
    for (k, v) in batch {
        match v {
            Some(val) => {
                model.insert(k, val);
            }
            None => {
                model.remove(&k);
            }
        }
    }

    // Cross-leaf batch including a large overflow value (exercises fallback cleanly).
    let big = vec![b'Z'; 2500];
    let cross: Vec<(Vec<u8>, Option<Vec<u8>>)> = vec![
        (b"key-00001".to_vec(), Some(big)),
        (b"key-00200".to_vec(), None),
        (b"key-00799".to_vec(), Some(b"tail-799".to_vec())),
    ];
    let cross_ops: Vec<Op<'_>> = cross.iter().map(|(k, v)| (k.as_slice(), v.as_deref())).collect();
    root = apply_sorted(&mut w, root, &cross_ops).unwrap();
    for (k, v) in cross {
        match v {
            Some(val) => {
                model.insert(k, val);
            }
            None => {
                model.remove(&k);
            }
        }
    }

    for (k, v) in &model {
        assert_eq!(get(&w, root, k).unwrap().as_deref(), Some(v.as_slice()));
    }
    assert_eq!(get(&w, root, b"key-00402").unwrap(), None);
    assert_eq!(get(&w, root, b"key-00200").unwrap(), None);
    w.set_directory_root(root);
    w.commit().unwrap();
}

#[test]
fn apply_sorted_same_size_inplace_and_single_child_ptr_replace() {
    use crate::btree::read::get;
    use crate::container::options::{CreateOptions, SyncMode};
    use crate::container::Container;
    use crate::io::MemVfs;
    use crate::pager::PageSource;
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::Arc;

    let vfs = Arc::new(MemVfs::new());
    let opts = CreateOptions { page_size: 4096, sync: SyncMode::Off, ..CreateOptions::default() };
    let c = Container::create_with(vfs, Path::new("/apply_inplace.pga"), &opts).unwrap();
    let mut w = c.begin_write().unwrap();
    let mut model = BTreeMap::new();
    let mut root = PageId::NONE;
    for i in 0..1200u32 {
        let k = format!("acc-{i:06}").into_bytes();
        let v = format!("bal-{i:06}-0000").into_bytes();
        root = w.put(root, &k, &v).unwrap().root;
        model.insert(k, v);
    }
    w.set_directory_root(root);
    w.commit().unwrap();

    // Update both child0 subtree and later child subtrees with same-size inline values.
    let orig_snap = c.snapshot();
    let before_root_page = orig_snap.read_page(orig_snap.directory_root()).unwrap();
    assert_eq!(before_root_page.kind, PageKind::Internal);
    let before_root_payload = before_root_page.payload.clone();
    drop(before_root_page);

    for target in [0u32, 1, 50, 500, 1199] {
        let mut w = c.begin_write().unwrap();
        let root = w.directory_root();
        let k = format!("acc-{target:06}").into_bytes();
        let v = format!("bal-{target:06}-9999").into_bytes();
        let new_root = apply_sorted(&mut w, root, &[(k.as_slice(), Some(v.as_slice()))]).unwrap();
        assert_ne!(new_root, root);
        // Verify root page length and separator bytes are unchanged except for the 8-byte child pointer.
        let old_p = w.read_page(root).unwrap();
        let new_p = w.read_page(new_root).unwrap();
        assert_eq!(old_p.payload.len(), new_p.payload.len());
        let mut diff_positions = Vec::new();
        for (idx, (a, b)) in old_p.payload.iter().zip(new_p.payload.iter()).enumerate() {
            if a != b {
                diff_positions.push(idx);
            }
        }
        assert!(!diff_positions.is_empty(), "target {target}");
        let first_diff = diff_positions[0];
        let last_diff = *diff_positions.last().unwrap();
        if target != 1199 {
            assert!(
                last_diff - first_diff < 8,
                "target {target}: expected only one 8-byte child ptr diff, got {diff_positions:?}"
            );
        }
        drop(old_p);
        drop(new_p);
        w.set_directory_root(new_root);
        w.commit().unwrap();
        model.insert(k, v);
    }

    let mut w = c.begin_write().unwrap();
    let mut root = w.directory_root();
    // Re-applying identical value is a true no-op returning the same root.
    let noop_k = b"acc-000500";
    let noop_v = b"bal-000500-9999";
    assert_eq!(apply_sorted(&mut w, root, &[(noop_k.as_slice(), Some(noop_v.as_slice()))]).unwrap(), root);

    // Multi-op same-size update within the same leaf (keys 0, 1, 2).
    let multi: Vec<(Vec<u8>, Vec<u8>)> = (0..3u32)
        .map(|i| (format!("acc-{i:06}").into_bytes(), format!("bal-{i:06}-7777").into_bytes()))
        .collect();
    let multi_ops: Vec<Op<'_>> = multi.iter().map(|(k, v)| (k.as_slice(), Some(v.as_slice()))).collect();
    root = apply_sorted(&mut w, root, &multi_ops).unwrap();
    for (k, v) in multi {
        model.insert(k, v);
    }

    // Ensure original committed root payload bytes remain intact (CoW immutability).
    assert_eq!(orig_snap.read_page(orig_snap.directory_root()).unwrap().payload, before_root_payload);
    assert_eq!(get(&orig_snap, orig_snap.directory_root(), b"acc-000000").unwrap().as_deref(), Some(&b"bal-000000-0000"[..]));

    for (k, v) in &model {
        assert_eq!(get(&w, root, k).unwrap().as_deref(), Some(v.as_slice()));
    }
    w.set_directory_root(root);
    w.commit().unwrap();
}

#[test]
fn apply_sorted_multi_leaf_fast_path_matches_model_and_writes_nothing_on_fallback() {
    use crate::btree::read::get;
    use crate::container::options::{CreateOptions, SyncMode};
    use crate::container::Container;
    use crate::io::MemVfs;
    use crate::pager::PageSource;
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::Arc;

    let vfs = Arc::new(MemVfs::new());
    let opts = CreateOptions { page_size: 4096, sync: SyncMode::Off, ..CreateOptions::default() };
    let c = Container::create_with(vfs, Path::new("/apply_multi.pga"), &opts).unwrap();
    let mut w = c.begin_write().unwrap();
    let mut model = BTreeMap::new();
    let mut root = PageId::NONE;
    for i in 0..2_000u32 {
        let k = format!("row-{i:06}").into_bytes();
        let v = format!("payload-{i:06}-init").into_bytes();
        root = w.put(root, &k, &v).unwrap().root;
        model.insert(k, v);
    }
    w.set_directory_root(root);
    w.commit().unwrap();

    let orig_snap = c.snapshot();
    let orig_root = orig_snap.directory_root();
    let orig_root_payload = orig_snap.read_page(orig_root).unwrap().payload.clone();

    // 1. Multi-leaf same-size inline updates across 8 distinct leaves in ONE walk.
    let mut w = c.begin_write().unwrap();
    let batch_same: Vec<(Vec<u8>, Vec<u8>)> = (0..8u32)
        .map(|s| {
            let id = s * 250 + 5;
            (format!("row-{id:06}").into_bytes(), format!("payload-{id:06}-upd1").into_bytes())
        })
        .collect();
    let ops_same: Vec<Op<'_>> = batch_same.iter().map(|(k, v)| (k.as_slice(), Some(v.as_slice()))).collect();
    let before_dirty = w.dirty_pages();
    let mut scratch = ApplyScratch::default();
    let FastOutcome::Replaced(new_root) = try_apply_fast(&mut w, orig_root, None, &ops_same, true, 0, &mut scratch).unwrap() else {
        panic!("expected multi-leaf fast path to handle 8 same-size updates");
    };
    assert_ne!(new_root, orig_root);
    // Should write at most 1 root + 8 leaves (or slightly more if 3-level tree, far below full decode).
    let wrote = w.dirty_pages() - before_dirty;
    assert!(wrote <= 12, "unexpected dirty page count: {wrote}");
    for (k, v) in batch_same {
        model.insert(k, v);
    }

    // 2. Multi-leaf mixed variable-length updates, inserts, and deletes in ONE walk.
    let batch_var: Vec<(Vec<u8>, Option<Vec<u8>>)> = vec![
        (b"row-000010".to_vec(), Some(b"short".to_vec())),
        (b"row-000010a".to_vec(), Some(b"brand-new-inline-row".to_vec())),
        (b"row-000400".to_vec(), None),
        (b"row-000900".to_vec(), Some(b"much-longer-inline-value-than-before-123456".to_vec())),
        (b"row-001500".to_vec(), None),
        (b"row-001999".to_vec(), Some(b"end-updated".to_vec())),
    ];
    let ops_var: Vec<Op<'_>> = batch_var.iter().map(|(k, v)| (k.as_slice(), v.as_deref())).collect();
    let FastOutcome::Replaced(new_root2) = try_apply_fast(&mut w, new_root, None, &ops_var, true, 0, &mut scratch).unwrap() else {
        panic!("expected multi-leaf fast path to handle mixed inline ops");
    };
    for (k, v) in batch_var {
        match v {
            Some(val) => {
                model.insert(k, val);
            }
            None => {
                model.remove(&k);
            }
        }
    }

    // 3. Re-applying unchanged multi-leaf ops returns FastOutcome::Unchanged with 0 dirty pages.
    let dirty_before_noop = w.dirty_pages();
    let noop_pairs: Vec<(Vec<u8>, Vec<u8>)> = vec![
        (b"row-000010".to_vec(), b"short".to_vec()),
        (b"row-001999".to_vec(), b"end-updated".to_vec()),
    ];
    let noop_ops: Vec<Op<'_>> = noop_pairs.iter().map(|(k, v)| (k.as_slice(), Some(v.as_slice()))).collect();
    assert!(matches!(
        try_apply_fast(&mut w, new_root2, None, &noop_ops, true, 0, &mut scratch).unwrap(),
        FastOutcome::Unchanged
    ));
    assert_eq!(w.dirty_pages(), dirty_before_noop);

    // 4. Fallback on overflow value in a later leaf writes ZERO dirty pages.
    let big = vec![b'X'; 3000];
    let dirty_before_fb = w.dirty_pages();
    let fb_ops: Vec<Op<'_>> = vec![
        (b"row-000011".as_slice(), Some(b"payload-000011-chg1".as_slice())),
        (b"row-001800".as_slice(), Some(big.as_slice())),
    ];
    assert!(matches!(
        try_apply_fast(&mut w, new_root2, None, &fb_ops, true, 0, &mut scratch).unwrap(),
        FastOutcome::Fallback
    ));
    assert_eq!(w.dirty_pages(), dirty_before_fb, "fallback must write zero pages");

    // Full apply_sorted handles the fallback cleanly.
    let final_root = apply_sorted(&mut w, new_root2, &fb_ops).unwrap();
    model.insert(b"row-000011".to_vec(), b"payload-000011-chg1".to_vec());
    model.insert(b"row-001800".to_vec(), big);

    // Original committed snapshot remains 100% untouched (CoW safety).
    assert_eq!(orig_snap.read_page(orig_root).unwrap().payload, orig_root_payload);
    assert_eq!(get(&orig_snap, orig_root, b"row-000005").unwrap().as_deref(), Some(&b"payload-000005-init"[..]));
    assert_eq!(get(&orig_snap, orig_root, b"row-000400").unwrap().as_deref(), Some(&b"payload-000400-init"[..]));

    for (k, v) in &model {
        assert_eq!(get(&w, final_root, k).unwrap().as_deref(), Some(v.as_slice()));
    }
    assert_eq!(get(&w, final_root, b"row-000400").unwrap(), None);
    assert_eq!(get(&w, final_root, b"row-001500").unwrap(), None);
    w.set_directory_root(final_root);
    w.commit().unwrap();
}
