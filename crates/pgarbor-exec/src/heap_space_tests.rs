use super::*;

/// PG `large_tuple_test` (insert.sql): with fillfactor 10 a 1000-byte tuple still goes on the page
/// that holds a small tuple, because a page with room for a nearly empty page counts as empty.
#[test]
fn a_large_tuple_fits_the_low_fillfactor_page_it_is_put_on() {
    let reserve = PAGE_SIZE * (100 - 10) / 100;
    let mut pages = Pages { reserve, used: Vec::new(), cursor: 0 };
    assert_eq!(pages.insert(32), 0);
    assert_eq!(pages.insert(1030), 0);
    assert_eq!(pages.used.len(), 1);
}

#[test]
fn dead_key_buf_and_encode_into_round_trip() {
    let key = dead_key_buf(16384, 42);
    assert_eq!(&key[..8], PREFIX);
    assert_eq!(&key[8..12], &16384u32.to_be_bytes());
    assert_eq!(&key[12..20], &42u64.to_be_bytes());

    let row = DeadRow {
        buckets: vec![DeadBucket {
            xid: u64::MAX,
            versions: 3,
            bytes: 128,
            hole: 64,
            stubs: 1,
            entries: 2,
            chunks: 4,
            chunk_bytes: 8000,
        }],
        left: 1,
        left_page: 7,
        left_xid: u64::MAX,
    };
    let mut stack = [0u8; 128];
    let mut heap = Vec::new();
    let encoded = row.encode_with(&mut stack, &mut heap);
    assert_eq!(DeadRow::decode(encoded).expect("decode"), row);
}

#[test]
fn dead_row_decodes_legacy_v0_v0b_and_v1_records() {
    // v0: 7 numbers (no left, left_page, chunk_bytes)
    let v0 = encode([10, 1, 64, 16, 0, 1, 2]);
    let decoded_v0 = DeadRow::decode(&v0).expect("decode v0");
    assert_eq!(
        decoded_v0,
        DeadRow {
            buckets: vec![DeadBucket {
                xid: 10,
                versions: 1,
                bytes: 64,
                hole: 16,
                stubs: 0,
                entries: 1,
                chunks: 2,
                chunk_bytes: 2 * chunk_space(FULL_CHUNK_TUPLE),
            }],
            left: 0,
            left_page: 0,
            left_xid: 0,
        }
    );

    // v0b: 9 numbers (with left, left_page; no chunk_bytes)
    let v0b = encode([12, 0, 0, 0, 1, 1, 1, 2, 3]);
    let decoded_v0b = DeadRow::decode(&v0b).expect("decode v0b");
    assert_eq!(
        decoded_v0b,
        DeadRow {
            buckets: vec![DeadBucket {
                xid: 12,
                versions: 0,
                bytes: 0,
                hole: 0,
                stubs: 1,
                entries: 1,
                chunks: 1,
                chunk_bytes: chunk_space(FULL_CHUNK_TUPLE),
            }],
            left: 2,
            left_page: 3,
            left_xid: 12,
        }
    );

    // v1: 10 numbers (with left, left_page, chunk_bytes)
    let v1 = encode([15, 2, 128, 32, 1, 3, 2, 1, 4, 4096]);
    let decoded_v1 = DeadRow::decode(&v1).expect("decode v1");
    assert_eq!(
        decoded_v1,
        DeadRow {
            buckets: vec![DeadBucket {
                xid: 15,
                versions: 2,
                bytes: 128,
                hole: 32,
                stubs: 1,
                entries: 3,
                chunks: 2,
                chunk_bytes: 4096,
            }],
            left: 1,
            left_page: 4,
            left_xid: 15,
        }
    );

    // v1 empty record
    let empty_v1 = encode([0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert!(DeadRow::decode(&empty_v1).expect("decode empty").is_empty());

    // v1 left-only record (no buckets)
    let left_only = encode([21, 0, 0, 0, 0, 0, 0, 2, 5, 0]);
    let decoded_left = DeadRow::decode(&left_only).expect("decode left_only");
    assert_eq!(decoded_left, DeadRow { buckets: Vec::new(), left: 2, left_page: 5, left_xid: 21 });
    let mut stack = [0u8; 128];
    let mut heap = Vec::new();
    assert_eq!(DeadRow::decode(decoded_left.encode_with(&mut stack, &mut heap)).expect("re-decode"), decoded_left);
}

#[test]
fn dead_row_v2_round_trips_multiple_buckets_and_caps_oldest() {
    let row = DeadRow {
        buckets: vec![
            DeadBucket { xid: 10, versions: 0, bytes: 0, hole: 32, stubs: 1, entries: 1, chunks: 1, chunk_bytes: 100 },
            DeadBucket { xid: 20, versions: 0, bytes: 0, hole: 16, stubs: 1, entries: 1, chunks: 2, chunk_bytes: 250 },
            DeadBucket { xid: 30, versions: 1, bytes: 96, hole: 0, stubs: 0, entries: 1, chunks: 0, chunk_bytes: 0 },
        ],
        left: 1,
        left_page: 2,
        left_xid: 5,
    };
    let mut stack = [0u8; 128];
    let mut heap = Vec::new();
    let encoded = row.encode_with(&mut stack, &mut heap);
    assert!(encoded.starts_with(&V2_TAG));
    assert_eq!(DeadRow::decode(encoded).expect("decode v2"), row);

    // Reject truncated v2 records cleanly.
    assert!(DeadRow::decode(&encoded[..encoded.len() - 1]).is_err());

    // Reject malformed v2 with zero bucket count.
    let mut bad = V2_TAG.to_vec();
    bad.extend(encode([0, 0, 0, 0]));
    assert!(DeadRow::decode(&bad).is_err());

    // Inserting beyond MAX_DEAD_BUCKETS coalesces the oldest two while keeping recent xids distinct.
    let mut capped = DeadRow::default();
    for xid in 1..=(MAX_DEAD_BUCKETS as u64 + 10) {
        let b = capped.bucket_mut(xid);
        b.versions += 1;
        b.bytes += 10;
        b.entries += 1;
    }
    assert_eq!(capped.buckets.len(), MAX_DEAD_BUCKETS);
    assert_eq!(capped.buckets.first().expect("first").xid, 11);
    assert_eq!(capped.buckets.first().expect("first").entries, 11);
    assert_eq!(capped.buckets.last().expect("last").xid, MAX_DEAD_BUCKETS as u64 + 10);
    assert_eq!(capped.buckets.last().expect("last").entries, 1);
    assert_eq!(capped.totals().entries, MAX_DEAD_BUCKETS as u64 + 10);
}

#[test]
fn per_xid_buckets_reclaim_old_versions_while_retaining_recent() {
    use crate::context::{NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;
    use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec};
    use pgarbor_catalog::model::{Persistence, RelKind};
    use pgarbor_catalog::testing;
    use pgarbor_common::KvWrite;
    use pgarbor_types::context::IoConfig;
    use pgarbor_types::TypeId;
    use std::cell::Cell;

    let (mut kv, env) = testing::bootstrapped().expect("bootstrap");
    let mut oid = 0;
    let spec = CreateTableSpec {
        namespace: env.creation_namespace().expect("ns"),
        name: "dead_bucket_t".into(),
        owner: env.current_user(),
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: vec![ColumnSpec::new("id", TypeId::INT4), ColumnSpec::new("v", TypeId::TEXT)],
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: Default::default(),
    };
    let (_, env) = testing::run(&mut kv, &env, |t| {
        oid = t.create_table(&spec)?.map(|c| c.table).unwrap_or(0);
        Ok(())
    })
    .expect("create table");
    let guc = NoGuc;
    let services = NoServices;
    let rng = Cell::new(1u128);
    let se = SessionEnv::new(env.clone(), IoConfig::default(), &guc, &services, &rng, 0, 0);
    let td = tabledesc::build_table_desc(&se, oid).expect("td");

    // Build a row updated across xid = 10, xid = 20, xid = 30.
    let mut dead = DeadRow::default();
    for (xid, old_size, new_size, chunk_count, chunk_bytes) in [
        (10u64, 160u64, 80u64, 1u64, 1200u64),
        (20u64, 80u64, 64u64, 2u64, 2400u64),
        (30u64, 64u64, 64u64, 1u64, 900u64),
    ] {
        dead.prune_earlier(xid, new_size);
        let b = dead.bucket_mut(xid);
        b.versions += 1;
        b.bytes += old_size;
        b.entries += 1;
        b.chunks += chunk_count;
        b.chunk_bytes += chunk_bytes;
    }
    assert_eq!(dead.buckets.len(), 3);
    assert_eq!(dead.buckets.iter().map(|b| b.xid).collect::<Vec<_>>(), vec![10, 20, 30]);
    assert_eq!(dead.buckets[0].stubs, 1);
    assert_eq!(dead.buckets[1].stubs, 1);
    assert_eq!(dead.buckets[2].versions, 1);
    assert_eq!(dead.buckets[2].stubs, 0);

    let mut txn = MemTxn::new();
    let mut stack = [0u8; 128];
    let mut heap = Vec::new();
    let key = dead_key_buf(oid, 1);
    txn.put(&key, dead.encode_with(&mut stack, &mut heap)).expect("put dead");

    let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
    let mut cx = ExecContext::new(&mut txn, se);

    // Survey at recent_from = 25: xid 10 & 20 are removable, xid 30 is recent.
    let space = Survey::open(&cx, &td, 25).expect("open survey").finish(&cx).expect("finish survey");
    assert_eq!(space.found.dead_rows, 3);
    assert_eq!(space.found.dead_entries, 3);
    assert_eq!(space.found.recent_rows, 1);
    assert_eq!(space.found.recent_entries, 1);
    assert_eq!(space.found.chunks, 4);
    assert_eq!(space.found.recent_chunks, 1);
    assert_eq!(space.referenced.first().copied(), Some(true));
    assert_eq!(space.recent.first().copied(), Some(true));

    // Apply VACUUM with recent_from = 25: xid 10 & 20 are reclaimed, xid 30 stays intact.
    let what = Cleanup {
        main: true,
        toast: true,
        rewrite_toast: false,
        truncate: false,
        truncate_toast: false,
        indexes: IndexCleanup::On,
        toast_indexes: IndexCleanup::On,
    };
    let outcome = space.vacuum(&mut cx, oid, &what).expect("vacuum");
    assert!(outcome.removed_entries);
    assert!(outcome.removed_chunks);
    assert_eq!(outcome.dead_rows, 1);
    outcome.apply(&mut cx, &[]).expect("apply");

    let after = DeadRow::decode(&cx.txn.get(&key).expect("get").expect("row retained")).expect("decode");
    assert_eq!(after.buckets.len(), 1);
    assert_eq!(after.buckets[0].xid, 30);
    assert_eq!(after.buckets[0].entries, 1);
    assert_eq!(after.buckets[0].versions, 1);
    assert_eq!(after.buckets[0].chunks, 1);
    assert_eq!(after.buckets[0].chunk_bytes, 900);

    // Subsequent survey at recent_from = 25 sees zero removable entries.
    let space2 = Survey::open(&cx, &td, 25).expect("open survey2").finish(&cx).expect("finish survey2");
    assert_eq!(space2.found.dead_entries, 1);
    assert_eq!(space2.found.recent_entries, 1);
    assert!(space2.referenced.iter().all(|&r| !r));

    // Once the snapshot advances past 30, VACUUM removes the entire record.
    let space3 = Survey::open(&cx, &td, 35).expect("open survey3").finish(&cx).expect("finish survey3");
    assert_eq!(space3.found.recent_rows, 0);
    let outcome3 = space3.vacuum(&mut cx, oid, &what).expect("vacuum3");
    assert_eq!(outcome3.dead_rows, 0);
    outcome3.apply(&mut cx, &[]).expect("apply3");
    assert!(cx.txn.get(&key).expect("get").is_none());
}

#[test]
fn vacuum_with_process_toast_false_keeps_only_old_toast_chunks() {
    let row = DeadRow {
        buckets: vec![
            DeadBucket { xid: 10, versions: 0, bytes: 0, hole: 32, stubs: 1, entries: 1, chunks: 2, chunk_bytes: 1500 },
            DeadBucket { xid: 20, versions: 0, bytes: 0, hole: 32, stubs: 1, entries: 1, chunks: 0, chunk_bytes: 0 },
            DeadBucket { xid: 30, versions: 1, bytes: 64, hole: 0, stubs: 0, entries: 1, chunks: 1, chunk_bytes: 700 },
        ],
        left: 0,
        left_page: 0,
        left_xid: 0,
    };
    let vac = Vacuumed {
        table: 1,
        pages: 1,
        all_visible: 0,
        dead_rows: 1,
        toast_pages: 1,
        removed_chunks: false,
        removed_entries: true,
        scanned_indexes: true,
        main: true,
        toast: false,
        keep_entries: false,
        recent_from: 25,
        moved: Vec::new(),
        records: true,
        map: None,
        vis_map: None,
    };
    let after = vac.vacuum_dead_row(1, &row);
    // xid=20 had no chunks so it is dropped; xid=10 keeps only its chunks; xid=30 stays verbatim.
    assert_eq!(
        after.buckets,
        vec![
            DeadBucket { xid: 10, chunks: 2, chunk_bytes: 1500, ..DeadBucket::default() },
            DeadBucket { xid: 30, versions: 1, bytes: 64, hole: 0, stubs: 0, entries: 1, chunks: 1, chunk_bytes: 700 },
        ]
    );
}

#[test]
fn vacuum_keep_entries_turns_old_buckets_into_stubs_and_clears_left_independently() {
    let row = DeadRow {
        buckets: vec![
            DeadBucket { xid: 10, versions: 0, bytes: 0, hole: 40, stubs: 1, entries: 1, chunks: 1, chunk_bytes: 800 },
            DeadBucket { xid: 30, versions: 1, bytes: 64, hole: 0, stubs: 0, entries: 1, chunks: 0, chunk_bytes: 0 },
        ],
        left: 1,
        left_page: 2,
        left_xid: 5,
    };
    let keep = Vacuumed {
        table: 1,
        pages: 3,
        all_visible: 0,
        dead_rows: 2,
        toast_pages: 1,
        removed_chunks: true,
        removed_entries: false,
        scanned_indexes: false,
        main: true,
        toast: true,
        keep_entries: true,
        recent_from: 25,
        moved: vec![(7, 1)],
        records: true,
        map: None,
        vis_map: None,
    };
    let after_keep = keep.vacuum_dead_row(7, &row);
    assert_eq!(after_keep.buckets[0], DeadBucket { xid: 10, stubs: 1, entries: 1, ..DeadBucket::default() });
    assert_eq!(after_keep.buckets[1], row.buckets[1]);
    assert_eq!(after_keep.left, 2);
    assert_eq!(after_keep.left_page, 2);
    assert_eq!(after_keep.left_xid, 10);

    // Later VACUUM with keep_entries = false clears old stubs and old `left`, keeping xid=30.
    let drop_old = Vacuumed { keep_entries: false, ..keep };
    let after_drop = drop_old.vacuum_dead_row(7, &after_keep);
    assert_eq!(after_drop.buckets, vec![row.buckets[1]]);
    assert_eq!((after_drop.left, after_drop.left_page, after_drop.left_xid), (0, 0, 0));
}

#[test]
fn changed_cols_mask_and_wide_vec_agree() {
    let old: Vec<Datum> = (0..70).map(Datum::Int4).collect();
    let mut new = old.clone();
    new[0] = Datum::Int4(999);
    new[63] = Datum::Int4(999);
    new[69] = Datum::Int4(999);
    let wide = ChangedCols::of(&old, &new);
    assert_eq!(wide.get(0), Some(true));
    assert_eq!(wide.get(1), Some(false));
    assert_eq!(wide.get(63), Some(true));
    assert_eq!(wide.get(69), Some(true));
    let narrow = ChangedCols::of(&old[..64], &new[..64]);
    assert!(matches!(narrow, ChangedCols::Mask { .. }));
    assert_eq!(narrow.get(0), Some(true));
    assert_eq!(narrow.get(1), Some(false));
    assert_eq!(narrow.get(63), Some(true));
    assert_eq!(narrow.get(64), None);
}

#[test]
fn vis_map_round_trip_and_disjoint_prefix() {
    let vm = VisMap {
        pages: 3,
        visible_below: 5001,
        fillfactor: 70,
        cursor: 2,
        runs: vec![(1, 0), (18, 1), (42, 2)],
        used: vec![512, 1024, 256],
    };
    let encoded = vm.encode();
    assert_eq!(VisMap::decode(&encoded).expect("decode"), vm);

    let key = vis_key(16384);
    assert_eq!(&key[..8], VIS_PREFIX);
    assert_ne!(&key[..8], PREFIX);
    assert_eq!(&key[8..12], &16384u32.to_be_bytes());
}

#[test]
fn incremental_visibility_matches_full_survey_across_mutations() {
    use crate::context::{NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;
    use crate::rowstore;
    use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec};
    use pgarbor_catalog::env::CatalogEnv;
    use pgarbor_catalog::model::stats::RelationStats;
    use pgarbor_catalog::model::{Persistence, RelKind};
    use pgarbor_catalog::testing;
    use pgarbor_common::MemKv;
    use pgarbor_types::context::IoConfig;
    use pgarbor_types::TypeId;
    use std::cell::Cell;

    fn make_table(fillfactor: u32) -> (MemKv, CatalogEnv, Oid) {
        let (mut kv, env) = testing::bootstrapped().expect("bootstrap");
        let mut oid = 0;
        let spec = CreateTableSpec {
            namespace: env.creation_namespace().expect("ns"),
            name: format!("vis_t_{fillfactor}"),
            owner: env.current_user(),
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("id", TypeId::INT4), ColumnSpec::new("v", TypeId::TEXT)],
            constraints: Vec::new(),
            options: vec![format!("fillfactor={fillfactor}")],
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        let (_, next) = testing::run(&mut kv, &env, |t| {
            oid = t.create_table(&spec)?.map(|c| c.table).unwrap_or(0);
            Ok(())
        })
        .expect("create table");
        (kv, next, oid)
    }

    fn with_ex<T>(
        txn: &mut MemTxn,
        env: &CatalogEnv,
        f: impl FnOnce(&mut Executor<'_, '_, '_>) -> Result<T>,
    ) -> T {
        let guc = NoGuc;
        let services = NoServices;
        let rng = Cell::new(1u128);
        let se = SessionEnv::new(env.clone(), IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(txn, se);
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);
        f(&mut ex).expect("exec")
    }

    fn run_vacuum(kv: &mut MemKv, env: &mut CatalogEnv, txn: &mut MemTxn, oid: Oid, td: &TableDesc) {
        let (visible_below, pages, all_visible) = with_ex(txn, env, |ex| {
            let space = survey(ex, td, u64::MAX, |_, _, _| {})?;
            let what = Cleanup {
                main: true,
                toast: true,
                rewrite_toast: false,
                // `MemTxn::alloc_rows` ignores tuple sizes when assigning slots (so `live_end` is 1 even for
                // multi-page tables); keep `truncate: false` here so `pages` matches `self.pages.used.len()`.
                truncate: false,
                truncate_toast: false,
                indexes: IndexCleanup::On,
                toast_indexes: IndexCleanup::On,
            };
            let outcome = space.vacuum(ex.cx, oid, &what)?;
            let (pages, all_visible) = (outcome.pages, outcome.all_visible);
            let below = space.visible_after_vacuum();
            outcome.apply(ex.cx, &[])?;
            Ok((below, pages, all_visible))
        });
        let (_, next) = testing::run(kv, env, |t| {
            t.update_stats(oid, |s: &mut RelationStats| {
                s.pages = pages as i32;
                s.all_visible = all_visible as i32;
                s.visible_below = visible_below;
            })
        })
        .expect("update stats");
        *env = next;
    }

    fn assert_matches_survey(txn: &mut MemTxn, env: &CatalogEnv, td: &TableDesc, live_rowids: &[u64], label: &str) {
        with_ex(txn, env, |ex| {
            let below = Visibility::visible_below(ex, td);
            assert!(below > 0, "{label}: expected visible_below > 0");
            let inc = try_incremental_visibility(ex, td, below, DeadRows::new(td.oid))?
                .unwrap_or_else(|| panic!("{label}: expected Incremental"));
            let full = Visibility::Surveyed(Box::new(survey(ex, td, 0, |_, _, _| {})?));
            for &rowid in live_rowids {
                assert_eq!(inc.covers(rowid), full.covers(rowid), "{label}: mismatch at rowid {rowid}");
            }
            Ok(())
        });
    }

    fn insert_n(txn: &mut MemTxn, env: &CatalogEnv, td: &TableDesc, start: i32, count: i32, payload_len: usize) -> Vec<u64> {
        let payload = "x".repeat(payload_len);
        with_ex(txn, env, |ex| {
            let mut ids = Vec::with_capacity(count as usize);
            for i in start..start + count {
                let row = vec![Datum::Int4(i), Datum::text(payload.clone())];
                let rowid = rowstore::insert_heap(ex, td, &row)?;
                ids.push(rowid);
            }
            Ok(ids)
        })
    }

    fn update_one(txn: &mut MemTxn, env: &CatalogEnv, td: &TableDesc, rowid: u64, new_val: &str) {
        with_ex(txn, env, |ex| {
            let Some(old) = rowstore::get_row(ex, td, rowid)? else {
                panic!("missing row {rowid}");
            };
            let new = vec![old[0].clone(), Datum::text(new_val)];
            let upd = Update::of(ex, td, &old, &new)?;
            updated(ex, td, rowid, &old, &upd)?;
            rowstore::write_row(ex, td, rowid, &new)?;
            Ok(())
        });
    }

    fn delete_one(txn: &mut MemTxn, env: &CatalogEnv, td: &TableDesc, rowid: u64) {
        with_ex(txn, env, |ex| {
            let Some(old) = rowstore::get_row(ex, td, rowid)? else {
                panic!("missing row {rowid}");
            };
            deleted(ex, td, rowid, &old)?;
            rowstore::delete_heap(ex, td.oid, rowid)?;
            Ok(())
        });
    }

    for ff in [100u32, 70u32] {
        // Case 1: clean inserts + VACUUM + same-size, smaller, and spilling larger update.
        let (mut kv, mut env, oid) = make_table(ff);
        let td = tabledesc::build_table_desc(&SessionEnv::new(env.clone(), IoConfig::default(), &NoGuc, &NoServices, &Cell::new(1u128), 0, 0), oid).expect("td");
        let mut txn = MemTxn::new();
        let ids = insert_n(&mut txn, &env, &td, 1, 80, 300);
        run_vacuum(&mut kv, &mut env, &mut txn, oid, &td);
        // Clean compact VACUUM must leave `has_records` false while storing `vis_key`.
        with_ex(&mut txn, &env, |ex| {
            assert!(!has_records(ex.cx, oid)?, "ff={ff}: vis_key must not pollute spc: range");
            assert!(ex.cx.txn.get(&vis_key(oid))?.is_some(), "ff={ff}: expected vis_key after clean VACUUM");
            Ok(())
        });
        // Same-size update
        update_one(&mut txn, &env, &td, ids[0], &"y".repeat(300));
        assert_matches_survey(&mut txn, &env, &td, &ids, &format!("ff={ff} same-size update"));
        // Smaller update on another row
        update_one(&mut txn, &env, &td, ids[30], "s");
        assert_matches_survey(&mut txn, &env, &td, &ids, &format!("ff={ff} smaller update"));
        // Larger update that spills off its home page
        update_one(&mut txn, &env, &td, ids[5], &"z".repeat(1800));
        assert_matches_survey(&mut txn, &env, &td, &ids, &format!("ff={ff} spilling update"));
        // Post-VACUUM inserts + updates
        let mut all_ids = ids.clone();
        all_ids.extend(insert_n(&mut txn, &env, &td, 81, 10, 400));
        assert_matches_survey(&mut txn, &env, &td, &all_ids, &format!("ff={ff} post-vacuum inserts + updates"));

        // Case 2: VACUUM after deletes (writes VisMap over fragmented SpaceMap), then delete + insert + update.
        delete_one(&mut txn, &env, &td, ids[10]);
        delete_one(&mut txn, &env, &td, ids[11]);
        delete_one(&mut txn, &env, &td, ids[40]);
        let mut remaining: Vec<u64> = all_ids.iter().copied().filter(|&id| id != ids[10] && id != ids[11] && id != ids[40]).collect();
        run_vacuum(&mut kv, &mut env, &mut txn, oid, &td);
        // Delete 1 row after VACUUM
        delete_one(&mut txn, &env, &td, remaining[0]);
        remaining.remove(0);
        assert_matches_survey(&mut txn, &env, &td, &remaining, &format!("ff={ff} post-delete-vacuum delete"));
        // Post-vacuum insert into freed space + update
        remaining.extend(insert_n(&mut txn, &env, &td, 200, 5, 250));
        update_one(&mut txn, &env, &td, remaining[20], &"w".repeat(1500));
        assert_matches_survey(&mut txn, &env, &td, &remaining, &format!("ff={ff} post-delete-vacuum insert+update"));

        // Case 3: Multi-version update (versions > 1) cleanly returns None and falls back to survey.
        update_one(&mut txn, &env, &td, remaining[20], &"q".repeat(100));
        with_ex(&mut txn, &env, |ex| {
            let below = Visibility::visible_below(ex, &td);
            assert!(try_incremental_visibility(ex, &td, below, DeadRows::new(td.oid))?.is_none(), "ff={ff}: versions > 1 must fall back");
            Ok(())
        });

        // Case 4: forget removes vis_key.
        with_ex(&mut txn, &env, |ex| {
            forget(ex.cx, oid, false)?;
            assert!(ex.cx.txn.get(&vis_key(oid))?.is_none(), "ff={ff}: forget must delete vis_key");
            Ok(())
        });
    }
}
