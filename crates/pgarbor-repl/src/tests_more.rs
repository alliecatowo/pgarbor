use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use pgarbor::{Database, OpenOptions, SessionOptions};
use pgarbor_wire::ServerConfig;

use super::query_rows;
use crate::{
    init_primary_identity, ReplicatedServer, ReplicationServer, ReplicationServerConfig,
    StandbyConfig, StandbyNode, SyncReplMode,
};

#[test]
fn canonical_history_replaces_mrepl_h_and_survives_compact() {
    use pgarbor_branches::{directory, BranchRef, POSTGRES_DATABASE_OID};
    use pgarbor_common::{BranchId, CommitSeq, KvRead, PageId};
    use pgarbor_storage::format::consts::FEATURE_HISTORY_RECLAIM;
    use pgarbor_storage::CompactOptions;

    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("repl_hist.pga");
    let db = Database::create(&db_path, OpenOptions::default()).expect("create");
    let main_rec = db
        .engine()
        .branches()
        .get(&BranchRef::name("main"))
        .expect("main branch");
    let alt_rec = db
        .engine()
        .branches()
        .create(
            "alt",
            &pgarbor_branches::CreateSource::branch("main"),
            &pgarbor_branches::CreateOptions::default(),
        )
        .expect("alt branch");

    // Commit tree root r1 ("v1"), then r2 ("v2") in separate WriteTxns so CoW preserves r1.
    let container = db.engine().container();
    let (r1, seq1) = {
        let mut w = container.begin_write().expect("w1");
        let root = w.put(PageId::NONE, b"k", b"v1").expect("put v1").root;
        let droot = w.directory_root();
        let ctx = pgarbor_branches::OpCtx { commit_seq: w.commit_seq(), now_unix_ms: 1000 };
        let new_dir = {
            let mut t = w.tree(droot);
            pgarbor_branches::ops::advance_head(
                &mut t,
                &ctx,
                &main_rec.id,
                main_rec.generation,
                POSTGRES_DATABASE_OID,
                root,
            )
            .expect("advance 1");
            t.root()
        };
        w.set_directory_root(new_dir);
        let seq = w.commit().expect("commit 1");
        (root, seq)
    };
    let main_after1 = db
        .engine()
        .branches()
        .get(&BranchRef::name("main"))
        .expect("main after 1");
    {
        let mut w = container.begin_write().expect("w2");
        let r2 = w.put(r1, b"k", b"v2").expect("put v2").root;
        let droot = w.directory_root();
        let ctx = pgarbor_branches::OpCtx { commit_seq: w.commit_seq(), now_unix_ms: 2000 };
        let new_dir = {
            let mut t = w.tree(droot);
            pgarbor_branches::ops::advance_head(
                &mut t,
                &ctx,
                &main_after1.id,
                main_after1.generation,
                POSTGRES_DATABASE_OID,
                r2,
            )
            .expect("advance 2");
            t.root()
        };
        w.set_directory_root(new_dir);
        w.commit().expect("commit 2");
    }

    // Record r1 on main AND a second entry on alt at the SAME commit_seq.
    crate::record_history_entry(
        &db,
        &crate::HistoryEntry {
            branch_id: main_rec.id.0,
            commit_seq: seq1.0,
            unix_us: 1_000_000,
            data_root: r1.0,
            directory_root: 0,
            extra_databases: Vec::new(),
        },
    )
    .expect("record main history");
    crate::record_history_entry(
        &db,
        &crate::HistoryEntry {
            branch_id: alt_rec.id.0,
            commit_seq: seq1.0,
            unix_us: 1_000_500,
            data_root: PageId::NONE.0,
            directory_root: 0,
            extra_databases: Vec::new(),
        },
    )
    .expect("record alt history");

    // Verify no legacy Mrepl_h: key was written, canonical H keys exist, and FEATURE_HISTORY_RECLAIM is set.
    {
        let snap = container.snapshot();
        assert_ne!(snap.superblock().feature_flags & FEATURE_HISTORY_RECLAIM, 0);
        let d = snap.directory();
        let mut legacy = b"Mrepl_h:".to_vec();
        legacy.extend_from_slice(&seq1.0.to_be_bytes());
        assert!(d.get(&legacy).expect("get legacy").is_none(), "legacy Mrepl_h: key must not be written");
        assert!(directory::load_history_entry(&d, &main_rec.id, seq1).expect("load main").is_some());
        assert!(directory::load_history_entry(&d, &alt_rec.id, seq1).expect("load alt").is_some());

        // Both branches coexist at seq1 and read_history_entries_after returns monotonic commit_seq order.
        let streamed = crate::meta::read_history_entries_after(&d, seq1.0 - 1, seq1.0).expect("read after");
        assert_eq!(streamed.len(), 2);
        assert_eq!(streamed[0].commit_seq, seq1.0);
        assert_eq!(streamed[1].commit_seq, seq1.0);
        assert!(streamed[0].branch_id < streamed[1].branch_id);
        assert!(streamed.iter().all(|e| e.directory_root == 0));
    }

    // Invalid extra_databases (db_oid == 5) is rejected cleanly.
    let bad = crate::record_history_entry(
        &db,
        &crate::HistoryEntry {
            branch_id: main_rec.id.0,
            commit_seq: seq1.0 + 999,
            unix_us: 3_000_000,
            data_root: PageId::NONE.0,
            directory_root: 0,
            extra_databases: vec![(POSTGRES_DATABASE_OID, PageId::NONE.0)],
        },
    );
    assert!(bad.is_err());

    // Compact must trace and remap the canonical H entry's data_root so "v1" stays readable!
    db.engine()
        .branches()
        .compact(&CompactOptions::default())
        .expect("compact");
    {
        let snap = container.snapshot();
        let d = snap.directory();
        let remapped = directory::load_history_entry(&d, &main_rec.id, seq1)
            .expect("load remapped")
            .expect("remapped entry present");
        let val = snap
            .tree(remapped.data_root)
            .expect("open remapped tree")
            .get(b"k")
            .expect("get k");
        assert_eq!(val, Some(b"v1".to_vec()), "compact must preserve and remap H data_root");
    }

    // Promote writes canonical H keys too (no Mrepl_h:).
    let pending_seq = CommitSeq(seq1.0 + 10);
    let pending = vec![crate::HistoryEntry {
        branch_id: main_rec.id.0,
        commit_seq: pending_seq.0,
        unix_us: 4_000_000,
        data_root: PageId::NONE.0,
        directory_root: 0,
        extra_databases: Vec::new(),
    }];
    let report = crate::standby::promote_database_with_history(&db, &pending).expect("promote");
    assert_eq!(report.history_entries_imported, 1);
    {
        let snap = container.snapshot();
        let d = snap.directory();
        let mut legacy = b"Mrepl_h:".to_vec();
        legacy.extend_from_slice(&pending_seq.0.to_be_bytes());
        assert!(d.get(&legacy).expect("get legacy").is_none());
        assert!(
            directory::load_history_entry(&d, &BranchId(main_rec.id.0), pending_seq)
                .expect("load promoted")
                .is_some()
        );
    }

    db.close().expect("close");
}

#[test]
fn replicated_server_sync_mode_blocks_sql_commit_until_standby_ack() {
    let dir = tempfile::tempdir().expect("tempdir");
    let primary_path = dir.path().join("replicated_sync_primary.pga");
    let standby_path = dir.path().join("replicated_sync_standby.pga");

    let primary_db = Database::create(&primary_path, OpenOptions::default()).expect("create");
    {
        let mut s = primary_db.session("main", SessionOptions::default()).expect("s");
        s.simple_query("CREATE TABLE sync_srv_t (id int primary key, v text)").expect("create t");
    }
    let initial_seq = primary_db.engine().container().commit_seq().0;

    let rcfg = ReplicationServerConfig {
        sync_mode: SyncReplMode::Sync { min_standbys: 1, timeout: Duration::from_secs(5) },
        ..ReplicationServerConfig::default()
    };
    let srv = ReplicatedServer::start(primary_db.clone(), ServerConfig::loopback("main"), rcfg)
        .expect("start replicated server");
    let sql_addr = srv.tcp_addr().expect("sql addr");

    let paused = Arc::new(AtomicBool::new(true));
    let reached_hook = Arc::new(AtomicBool::new(false));
    let p_flag = Arc::clone(&paused);
    let r_flag = Arc::clone(&reached_hook);
    let mut scfg = StandbyConfig::new(srv.replication_url(), &standby_path);
    scfg.before_ack = Some(Arc::new(move |seq| {
        if seq > initial_seq && p_flag.load(Ordering::Acquire) {
            r_flag.store(true, Ordering::Release);
            while p_flag.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }));
    let standby = StandbyNode::start(scfg).expect("start standby");
    standby.wait_ready(Duration::from_secs(10)).expect("standby ready");

    let writer = std::thread::spawn(move || {
        query_rows(sql_addr, "INSERT INTO sync_srv_t VALUES (1, 'synced')")
    });

    for _ in 0..200 {
        if reached_hook.load(Ordering::Acquire) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(reached_hook.load(Ordering::Acquire), "standby did not receive commit before ack gate");
    std::thread::sleep(Duration::from_millis(50));
    assert!(!writer.is_finished(), "ReplicatedServer SQL commit must block on SyncReplMode::Sync");

    paused.store(false, Ordering::Release);
    let _ = writer.join().expect("join writer").expect("insert ok");

    standby.shutdown();
    srv.shutdown().expect("shutdown replicated server");
    primary_db.close().expect("close primary");
}

#[test]
fn standby_rejects_commit_batch_pages_sent_mismatch() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let dir = tempfile::tempdir().expect("tempdir");
    let primary_path = dir.path().join("mock_src.pga");
    let standby_path = dir.path().join("mismatch_standby.pga");
    let db = Database::create(&primary_path, OpenOptions::default()).expect("create");
    let id = init_primary_identity(&db).expect("init");
    let sb = db.engine().container().superblock();
    let sb_image = sb.encode().expect("encode sb");
    db.close().expect("close");

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
    let addr = listener.local_addr().expect("addr");
    let mock = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut magic = [0u8; 8];
        stream.read_exact(&mut magic).expect("read magic");
        stream.write_all(&crate::REPL_MAGIC).expect("write magic");
        let _ = crate::protocol::recv_repl_frame(&mut stream).expect("recv hello");
        crate::protocol::send_repl_frame(
            &mut stream,
            &crate::protocol::ReplFrame::Welcome(crate::protocol::WelcomeMsg {
                protocol_version: crate::REPL_PROTOCOL_VERSION,
                page_size: sb.page_size,
                db_uuid: id.db_uuid,
                writer_id: id.writer_id,
                writer_epoch: id.writer_epoch,
                page_generation: id.page_generation,
                commit_seq: sb.commit_seq.0,
                page_count: sb.page_count,
                mode: crate::protocol::MODE_FULL,
                writer_history: id.writer_history,
            }),
        )
        .expect("send welcome");
        // Claim 2 pages were sent while sending 0 PageData frames.
        crate::protocol::send_repl_frame(
            &mut stream,
            &crate::protocol::ReplFrame::CommitBatch(crate::protocol::CommitBatchMsg {
                commit_seq: sb.commit_seq.0,
                page_count: sb.page_count,
                directory_root: sb.directory_root.0,
                superblock_image: sb_image,
                writer_id: id.writer_id,
                writer_epoch: id.writer_epoch,
                page_generation: id.page_generation,
                pages_sent: 2,
                history_entries: Vec::new(),
            }),
        )
        .expect("send batch");
        stream.flush().expect("flush");
    });

    let standby = StandbyNode::start(StandbyConfig::new(format!("pgarbor-repl://{addr}"), &standby_path))
        .expect("start standby");
    let err = standby.wait_ready(Duration::from_secs(5)).expect_err("pages_sent mismatch must fail");
    assert_eq!(err.sqlstate.code(), "08P01");
    assert!(err.message.contains("pages_sent"), "unexpected error: {}", err.message);
    standby.shutdown();
    mock.join().expect("join mock");
}

#[test]
fn standby_full_resync_removes_stale_wal_sidecars() {
    let dir = tempfile::tempdir().expect("tempdir");
    let primary_path = dir.path().join("wal_primary.pga");
    let standby_path = dir.path().join("wal_standby.pga");
    let stale_wal = pgarbor_storage::wal::wal_path_for(&standby_path);
    let stale_wal_tmp = pgarbor_storage::wal::wal_tmp_path_for(&standby_path);
    std::fs::write(&stale_wal, b"stale-wal").expect("seed wal");
    std::fs::write(&stale_wal_tmp, b"stale-wal-tmp").expect("seed wal tmp");

    let primary_db = Database::create(&primary_path, OpenOptions::default()).expect("create");
    let repl_srv = ReplicationServer::start(primary_db.clone(), ReplicationServerConfig::default())
        .expect("start repl");
    let standby = StandbyNode::start(StandbyConfig::new(repl_srv.url(), &standby_path))
        .expect("start standby");
    standby.wait_ready(Duration::from_secs(10)).expect("ready");
    assert!(!stale_wal.exists(), "stale .wal must be unlinked on full resync");
    assert!(!stale_wal_tmp.exists(), "stale .wal.tmp must be unlinked on full resync");

    standby.shutdown();
    repl_srv.shutdown().expect("stop repl");
    primary_db.close().expect("close primary");
}
