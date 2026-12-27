//! Wave 4F integration tests verifying speed optimizations end-to-end:
//! batched B+tree delete, subtree-drop range delete, bottom-up bulk/splice build,
//! GiST/SP-GiST pruned traversal, `synchronous_commit=off` power-cut safety,
//! and lazy `pg_catalog` virtual relation streaming.

use pgarbor::{Database, SessionOptions};
use pgarbor_catalog::builtin::relid;
use pgarbor_catalog::session::NullSessionInfo;
use pgarbor_catalog::vrel::{rows_produced_on_this_thread, scan, scan_limit, ScanContext, ScanRequest};
use pgarbor_common::SqlState;
use pgarbor_core::durability::{
    reject_wal_sync_method_weakening, validate_wal_sync_method, CommitSyncPlan, SynchronousCommit,
};
use pgarbor_exec::gist_tree::{bulk_build as gist_bulk_build, search as gist_search, search_knn, Bounds2D, BoxPredicate};
use pgarbor_exec::memtxn::MemTxn;
use pgarbor_exec::spgist_tree::{quad_bulk_build, quad_search_box, radix_bulk_build, radix_search_prefix, QuadBox};
use pgarbor_storage::batch::WriteBatch;
use pgarbor_storage::btree::bulk::{apply_batch, build_from_sorted};
use pgarbor_storage::btree::delete::{delete_batch, delete_range};
use pgarbor_storage::btree::RangeIter;
use pgarbor_storage::{Container, CreateOptions, MemVfs, SyncMode};
use pgarbor_types::{Datum, IoConfig};
use std::ops::Bound;
use std::path::Path;
use std::sync::Arc;

#[test]
fn batched_delete_and_range_drop_200k_rows() {
    let vfs = Arc::new(MemVfs::new());
    let c = Container::create_with(
        vfs,
        Path::new("/batch_del.pga"),
        &CreateOptions { sync: SyncMode::Off, ..CreateOptions::default() },
    )
    .unwrap();
    let root = {
        let mut w = c.begin_write().unwrap();
        let mut items = (0..200_000u32).map(|i| Ok((i.to_be_bytes().to_vec(), i.to_le_bytes().to_vec())));
        let root = build_from_sorted(&mut w, &mut items).unwrap();
        w.set_directory_root(root);
        let _ = w.commit().unwrap();
        root
    };
    let mut keys: Vec<Vec<u8>> = (0..200_000u32).filter(|i| i % 2 == 0).map(|i| i.to_be_bytes().to_vec()).collect();
    keys.reverse();
    let mut refs: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
    {
        let mut w = c.begin_write().unwrap();
        let (after, removed) = delete_batch(&mut w, root, &mut refs).unwrap();
        assert_eq!(removed, 100_000);
        let remaining = RangeIter::new(&w, after, Bound::Unbounded, Bound::Unbounded).unwrap().count();
        assert_eq!(remaining, 100_000);
    }
    {
        let mut w = c.begin_write().unwrap();
        let dropped = delete_range(&mut w, root, Bound::Unbounded, Bound::Unbounded).unwrap();
        assert_eq!(dropped.deleted, 200_000);
        assert!(dropped.root.is_none());
    }
}

#[test]
fn right_edge_bulk_splice_and_order_by_desc_limit_1() {
    let vfs = Arc::new(MemVfs::new());
    let c = Container::create_with(
        vfs,
        Path::new("/splice.pga"),
        &CreateOptions { sync: SyncMode::Off, ..CreateOptions::default() },
    )
    .unwrap();
    {
        let mut w = c.begin_write().unwrap();
        let mut base = (0..500u32).map(|i| Ok((format!("a{i:06}").into_bytes(), vec![1u8; 8])));
        let root = build_from_sorted(&mut w, &mut base).unwrap();
        let mut batch = WriteBatch::new();
        for i in 0..2_000u32 {
            batch.put(format!("b{i:06}").as_bytes(), &[2u8; 8]);
        }
        let merged = apply_batch(&mut w, root, &batch).unwrap();
        let count = RangeIter::new(&w, merged, Bound::Unbounded, Bound::Unbounded).unwrap().count();
        assert_eq!(count, 2_500);
    }

    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.simple_query("CREATE TABLE t (id int); INSERT INTO t SELECT g FROM generate_series(1, 1000) g;").unwrap();
    s.simple_query("ALTER TABLE t ADD PRIMARY KEY (id);").unwrap();
    let out = s.simple_query("SELECT id FROM t ORDER BY id DESC LIMIT 1;").unwrap();
    assert_eq!(out[0].result.rows()[0][0], Datum::Int4(1000));
}

#[test]
fn gist_and_spgist_trees_prune_subtrees() {
    let mut kv = MemTxn::new();
    let boxes: Vec<(Bounds2D, u64)> = (0..60u64)
        .flat_map(|x| (0..60u64).map(move |y| (Bounds2D::point(x as f64, y as f64), x * 60 + y + 1)))
        .collect();
    gist_bulk_build(&mut kv, 40001, 0, &boxes).unwrap();
    let (hits, gstats) = gist_search(
        &kv,
        40001,
        0,
        BoxPredicate::Overlaps(Bounds2D { min_x: 5.0, min_y: 5.0, max_x: 6.0, max_y: 6.0 }),
    )
    .unwrap();
    assert_eq!(hits.len(), 4);
    assert!(gstats.internal_pruned > 0);
    let (knn, _) = search_knn(&kv, 40001, 0, 30.0, 30.0, 1).unwrap();
    assert_eq!(knn[0].0, 30 * 60 + 30 + 1);

    let pts: Vec<(f64, f64, u64)> = (0..40u64)
        .flat_map(|x| (0..40u64).map(move |y| (x as f64, y as f64, x * 40 + y + 1)))
        .collect();
    quad_bulk_build(&mut kv, 40002, 0, &pts).unwrap();
    let (qhits, qstats) = quad_search_box(
        &kv,
        40002,
        0,
        QuadBox { min_x: 2.0, min_y: 2.0, max_x: 4.0, max_y: 4.0 },
    )
    .unwrap();
    assert_eq!(qhits.len(), 9);
    assert!(qstats.subtrees_pruned > 0);

    let mut rows = Vec::new();
    for p in ["apple", "berry", "cherry", "date"] {
        for i in 0..50u64 {
            rows.push((format!("{p}-{i:03}").into_bytes(), rows.len() as u64 + 1));
        }
    }
    radix_bulk_build(&mut kv, 40003, 0, &rows).unwrap();
    let (rhits, rstats) = radix_search_prefix(&kv, 40003, 0, b"cherry-02").unwrap();
    assert_eq!(rhits.len(), 10);
    assert!(rstats.subtrees_pruned >= 3);
}

#[test]
fn durability_and_lazy_vrel_contracts() {
    assert!(!CommitSyncPlan::for_mode(SynchronousCommit::Off).write_superblock_now);
    assert!(validate_wal_sync_method("open_datasync").unwrap().keeps_full_sync);
    assert_eq!(
        reject_wal_sync_method_weakening("fsync", true).unwrap_err().sqlstate,
        SqlState::FEATURE_NOT_SUPPORTED
    );

    let (_, env) = pgarbor_catalog::testing::bootstrapped().unwrap();
    let info = NullSessionInfo;
    let io = IoConfig::default();
    let ctx = ScanContext { env: &env, session: &info, io_config: &io };
    let before = rows_produced_on_this_thread();
    let first = scan_limit(&ctx, relid::PG_PROC, &ScanRequest::all(), Some(1)).unwrap();
    assert_eq!(rows_produced_on_this_thread() - before, 1);
    let full = scan(&ctx, relid::PG_PROC, &ScanRequest::all()).unwrap();
    assert_eq!(first[0], full[0]);
}
