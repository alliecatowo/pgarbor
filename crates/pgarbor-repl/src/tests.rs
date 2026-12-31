use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use pgarbor::{Database, OpenOptions, SessionOptions, VerifyLevel};
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_wire::client::WireClient;
use pgarbor_wire::ServerConfig;

use crate::{
    bump_page_generation, init_primary_identity, parse_listen_addr, parse_primary_url,
    promote_file, read_identity, validate_stale_primary_rejoin, ReplicatedServer,
    ReplicationServer, ReplicationServerConfig, StandbyConfig, StandbyNode, SyncReplMode,
};

#[path = "tests_more.rs"]
mod tests_more;

fn query_rows(url_addr: SocketAddr, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
    let mut client = WireClient::connect_tcp(url_addr, "postgres", "postgres", None)?;
    let resp = client.simple_query(sql)?;
    if let Some(err) = resp.error {
        let code = SqlState::from_code(err.sqlstate()).unwrap_or(SqlState::INTERNAL_ERROR);
        let _ = client.terminate();
        return Err(PgError::new(code, err.message()));
    }
    let out = resp
        .results
        .into_iter()
        .flat_map(|rs| rs.rows)
        .map(|row| {
            row.into_iter()
                .map(|c| c.map(|b| String::from_utf8_lossy(&b).into_owned()))
                .collect()
        })
        .collect();
    let _ = client.terminate();
    Ok(out)
}

#[test]
fn url_parser_accepts_schemes_and_rejects_bad_inputs() {
    assert_eq!(parse_primary_url("pgarbor-repl://127.0.0.1:5439").unwrap(), "127.0.0.1:5439");
    assert_eq!(parse_primary_url("postgres://user@127.0.0.1:5432/postgres").unwrap(), "127.0.0.1:5432");
    assert_eq!(parse_primary_url("[::1]:6000").unwrap(), "[::1]:6000");
    assert!(parse_primary_url("").is_err());
    assert!(parse_primary_url("http://127.0.0.1:5432").is_err());
    assert!(parse_primary_url("127.0.0.1:0").is_err());
    assert!(parse_primary_url("127.0.0.1").is_err());
    assert_eq!(parse_listen_addr("127.0.0.1:0").unwrap(), ("127.0.0.1".into(), 0));
    assert_eq!(parse_listen_addr("[::1]:5439").unwrap(), ("::1".into(), 5439));
}

#[test]
fn primary_writes_standby_reads_reclaim_kill_restart_promote_and_fence() {
    let dir = tempfile::tempdir().expect("tempdir");
    let primary_path = dir.path().join("primary.pga");
    let standby_path = dir.path().join("standby.pga");

    let primary_db = Database::create(&primary_path, OpenOptions::default()).expect("create primary");
    let repl_srv = ReplicationServer::start(primary_db.clone(), ReplicationServerConfig::default())
        .expect("start repl");
    let repl_url = repl_srv.url();
    let stale_identity = repl_srv.identity().clone();

    let mut scfg = StandbyConfig::new(&repl_url, &standby_path);
    scfg.reclaim_grace = Duration::ZERO;
    scfg.reclaim_report_only = false;
    let standby = StandbyNode::start(scfg).expect("start standby");
    standby.wait_ready(Duration::from_secs(10)).expect("standby ready");

    {
        let mut s = primary_db.session("main", SessionOptions::default()).expect("primary session");
        s.simple_query("CREATE TABLE items (id int primary key, v text)").expect("create");
        for i in 1..=5 {
            s.simple_query(&format!("INSERT INTO items VALUES ({i}, 'val-{i}')")).expect("insert");
        }
        s.simple_query("UPDATE items SET v = 'updated-1' WHERE id = 1").expect("update");
        let seq = primary_db.engine().container().commit_seq().0;
        repl_srv.notify_commit(seq);
    }

    let target_seq = primary_db.engine().container().commit_seq().0;
    let st = standby.wait_for_commit(target_seq, Duration::from_secs(10)).expect("standby caught up");
    assert_eq!(st.applied_commit_seq, target_seq);
    assert!(standby.history().iter().any(|h| h.commit_seq == target_seq));

    let read_addr = standby.read_addr().expect("read addr");
    let rows = query_rows(read_addr, "SELECT id, v FROM items ORDER BY id").expect("standby read");
    assert_eq!(
        rows,
        vec![
            vec![Some("1".into()), Some("updated-1".into())],
            vec![Some("2".into()), Some("val-2".into())],
            vec![Some("3".into()), Some("val-3".into())],
            vec![Some("4".into()), Some("val-4".into())],
            vec![Some("5".into()), Some("val-5".into())],
        ]
    );
    let write_err = query_rows(read_addr, "INSERT INTO items VALUES (99, 'nope')").expect_err("write must fail");
    assert_eq!(write_err.sqlstate.code(), "25006");

    let reclaim = standby.run_reclaim_pass().expect("reclaim pass");
    assert!(reclaim.reachable_pages > 0);
    assert!(reclaim.total_pages >= reclaim.reachable_pages);
    assert!(reclaim.unmarked_pages > 0);

    standby.shutdown();
    repl_srv.shutdown().expect("stop repl");
    primary_db.close().expect("close primary");
    drop(standby);
    drop(repl_srv);
    drop(primary_db);

    let primary_db2 = Database::open(&primary_path, OpenOptions::default()).expect("reopen primary");
    let repl_srv2 = ReplicationServer::start(primary_db2.clone(), ReplicationServerConfig::default())
        .expect("restart repl");
    let mut scfg2 = StandbyConfig::new(repl_srv2.url(), &standby_path);
    scfg2.reclaim_grace = Duration::from_secs(600);
    let standby2 = StandbyNode::start(scfg2).expect("restart standby");
    standby2.wait_ready(Duration::from_secs(10)).expect("standby2 ready");
    let s2_seq = {
        let mut s = primary_db2.session("main", SessionOptions::default()).expect("s2");
        s.simple_query("INSERT INTO items VALUES (6, 'after-restart')").expect("insert 6");
        let seq = primary_db2.engine().container().commit_seq().0;
        repl_srv2.notify_commit(seq);
        seq
    };
    standby2.wait_for_commit(s2_seq, Duration::from_secs(10)).expect("standby2 caught up");
    let rows2 = query_rows(standby2.read_addr().expect("addr2"), "SELECT count(*) FROM items").expect("count");
    assert_eq!(rows2, vec![vec![Some("6".into())]]);

    standby2.shutdown();
    drop(standby2);
    let promoted = promote_file(&standby_path, VerifyLevel::Roots).expect("promote");
    assert_ne!(promoted.new_writer_id, promoted.old_writer_id);
    assert_eq!(promoted.new_writer_epoch, promoted.old_writer_epoch + 1);
    assert!(promoted.history_entries_imported > 0);

    let promoted_db = Database::open(&standby_path, OpenOptions::default()).expect("open promoted");
    let promoted_srv = ReplicatedServer::start(
        promoted_db.clone(),
        ServerConfig::loopback("main"),
        ReplicationServerConfig::default(),
    )
    .expect("start promoted server");
    let promoted_rows = query_rows(
        promoted_srv.tcp_addr().expect("promoted tcp"),
        "INSERT INTO items VALUES (7, 'promoted'); SELECT v FROM items WHERE id = 7",
    )
    .expect("promoted write+read");
    assert_eq!(promoted_rows, vec![vec![Some("promoted".into())]]);

    let promoted_id = read_identity(&promoted_db).expect("promoted identity");
    let fence_err = validate_stale_primary_rejoin(&promoted_id, &stale_identity)
        .expect_err("stale primary must be rejected");
    assert_eq!(fence_err.sqlstate.code(), "55000");

    let diverged_path = dir.path().join("diverged.pga");
    let div_db = Database::create(&diverged_path, OpenOptions::default()).expect("create diverged");
    init_primary_identity(&div_db).expect("init diverged");
    div_db.close().expect("close diverged");
    drop(div_db);
    let div_standby = StandbyNode::start(StandbyConfig::new(
        promoted_srv.replication_url(),
        &diverged_path,
    ))
    .expect("start diverged standby");
    let mut got_err = None;
    for _ in 0..100 {
        if let Some(e) = div_standby.fatal_error() {
            got_err = Some(e);
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    div_standby.shutdown();
    let err = got_err.expect("diverged standby must fail loudly");
    assert_eq!(err.sqlstate.code(), "55000");

    promoted_srv.shutdown().expect("stop promoted");
    promoted_db.close().expect("close promoted");
    repl_srv2.shutdown().expect("stop repl2");
    primary_db2.close().expect("close primary2");
}

#[test]
fn synchronous_ack_waits_without_holding_writer_mutex() {
    let dir = tempfile::tempdir().expect("tempdir");
    let primary_path = dir.path().join("sync_primary.pga");
    let standby_path = dir.path().join("sync_standby.pga");

    let primary_db = Database::create(&primary_path, OpenOptions::default()).expect("create");
    {
        let mut s = primary_db.session("main", SessionOptions::default()).expect("s");
        s.simple_query("CREATE TABLE sync_t (id int primary key, v text)").expect("create t");
    }
    let rcfg = ReplicationServerConfig {
        sync_mode: SyncReplMode::Sync { min_standbys: 1, timeout: Duration::from_secs(5) },
        ..ReplicationServerConfig::default()
    };
    let repl_srv = ReplicationServer::start(primary_db.clone(), rcfg).expect("start repl");

    let paused = Arc::new(AtomicBool::new(true));
    let reached_hook = Arc::new(AtomicBool::new(false));
    let p_flag = Arc::clone(&paused);
    let r_flag = Arc::clone(&reached_hook);
    let mut scfg = StandbyConfig::new(repl_srv.url(), &standby_path);
    let initial_seq = primary_db.engine().container().commit_seq().0;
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

    let seq_a = {
        let mut s = primary_db.session("main", SessionOptions::default()).expect("s_a");
        s.simple_query("INSERT INTO sync_t VALUES (1, 'a')").expect("insert a");
        let seq = primary_db.engine().container().commit_seq().0;
        repl_srv.notify_commit(seq);
        seq
    };
    let hub = repl_srv.hub();
    let mode = SyncReplMode::Sync { min_standbys: 1, timeout: Duration::from_secs(5) };
    let waiter_a = std::thread::spawn(move || hub.wait_for_sync_ack(seq_a, &mode));

    for _ in 0..100 {
        if reached_hook.load(Ordering::Acquire) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(reached_hook.load(Ordering::Acquire), "standby did not reach before_ack gate for {seq_a}");

    let seq_b = {
        let mut s = primary_db.session("main", SessionOptions::default()).expect("s_b");
        s.simple_query("INSERT INTO sync_t VALUES (2, 'b')").expect("insert b");
        let seq = primary_db.engine().container().commit_seq().0;
        repl_srv.notify_commit(seq);
        seq
    };
    assert!(seq_b > seq_a);
    assert!(!waiter_a.is_finished(), "writer A must still be blocked awaiting standby ack");

    paused.store(false, Ordering::Release);
    let ack = waiter_a.join().expect("join A").expect("sync ack ok");
    assert_eq!(ack.commit_seq, seq_a);
    assert!(ack.acked_standbys >= 1);

    standby.wait_for_commit(seq_b, Duration::from_secs(10)).expect("standby applied B");
    standby.shutdown();
    repl_srv.shutdown().expect("stop repl");
    primary_db.close().expect("close primary");
}

#[test]
fn page_generation_mismatch_is_rejected_loudly() {
    let dir = tempfile::tempdir().expect("tempdir");
    let primary_path = dir.path().join("gen_primary.pga");
    let standby_path = dir.path().join("gen_standby.pga");

    let primary_db = Database::create(&primary_path, OpenOptions::default()).expect("create");
    let repl_srv = ReplicationServer::start(primary_db.clone(), ReplicationServerConfig::default())
        .expect("start repl");
    let standby = StandbyNode::start(StandbyConfig::new(repl_srv.url(), &standby_path))
        .expect("start standby");
    standby.wait_ready(Duration::from_secs(10)).expect("ready");
    standby.shutdown();
    drop(standby);

    let page_gen = bump_page_generation(&primary_db).expect("bump page gen");
    assert_eq!(page_gen, 1);

    let standby2 = StandbyNode::start(StandbyConfig::new(repl_srv.url(), &standby_path))
        .expect("restart standby");
    let mut got_err = None;
    for _ in 0..100 {
        if let Some(e) = standby2.fatal_error() {
            got_err = Some(e);
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    standby2.shutdown();
    let err = got_err.expect("page generation mismatch must fail loudly");
    assert_eq!(err.sqlstate.code(), "55000");
    assert!(err.message.contains("page generation"), "unexpected message: {}", err.message);

    repl_srv.shutdown().expect("stop repl");
    primary_db.close().expect("close primary");
}

#[test]
fn bump_page_generation_never_downgrades_below_backup_or_file_identity() {
    use pgarbor_common::{KvRead, KvWrite};

    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("gen_monotonic.pga");
    let db = Database::create(&path, OpenOptions::default()).expect("create");
    let c = db.engine().container();

    // Advance Mbackup_identity to page_generation = 5 while Mpage_generation is absent.
    for expected in 1..=5u64 {
        let id = pgarbor_storage::backup::bump_page_generation(c).expect("bump backup identity");
        assert_eq!(id.page_generation, expected);
    }
    assert!(c.snapshot().directory().get(crate::META_PAGE_GENERATION).expect("read Mpage_generation").is_none());

    let g1 = bump_page_generation(&db).expect("bump after backup identity");
    assert_eq!(g1, 6);
    assert_eq!(c.wal_page_generation(), 6);
    let stored1 = c
        .snapshot()
        .directory()
        .get(crate::META_PAGE_GENERATION)
        .expect("read Mpage_generation")
        .expect("Mpage_generation present");
    assert_eq!(u64::from_le_bytes(stored1.as_slice().try_into().expect("8 bytes")), 6);

    // Seed Mfile_identity (dev, ino, page_generation) with page_generation = 12 (> Mpage_generation).
    let mut file_id = [0u8; 24];
    file_id[16..24].copy_from_slice(&12u64.to_le_bytes());
    {
        let mut w = c.begin_write().expect("begin write");
        let dir_root = w.directory_root();
        let mut t = w.tree(dir_root);
        t.put(b"Mfile_identity", &file_id).expect("put file identity");
        let new_root = t.root();
        w.set_directory_root(new_root);
        w.set_wal_page_generation(12);
        w.commit().expect("commit file identity");
    }

    let g2 = bump_page_generation(&db).expect("bump after file identity");
    assert_eq!(g2, 13);
    assert_eq!(c.wal_page_generation(), 13);
    let stored2 = c
        .snapshot()
        .directory()
        .get(crate::META_PAGE_GENERATION)
        .expect("read Mpage_generation")
        .expect("Mpage_generation present");
    assert_eq!(u64::from_le_bytes(stored2.as_slice().try_into().expect("8 bytes")), 13);

    db.close().expect("close db");
}

#[test]
fn worker_handles_are_pruned_across_reconnects_and_auth_token_enforced() {
    let dir = tempfile::tempdir().expect("tempdir");
    let primary_path = dir.path().join("auth_primary.pga");
    let primary_db = Database::create(&primary_path, OpenOptions::default()).expect("create");
    {
        let mut s = primary_db.session("main", SessionOptions::default()).expect("s");
        s.simple_query("CREATE TABLE t (id int primary key)").expect("create t");
    }

    // Non-loopback bind without auth_token or allow_nonloopback is refused.
    let bad_cfg = ReplicationServerConfig {
        host: "0.0.0.0".to_string(),
        ..ReplicationServerConfig::default()
    };
    let err = ReplicationServer::start(primary_db.clone(), bad_cfg)
        .err()
        .expect("unauth non-loopback must fail");
    assert_eq!(err.sqlstate.code(), "22023");

    let rcfg = ReplicationServerConfig {
        max_standbys: 2,
        auth_token: Some("s3cr3t-token".to_string()),
        ..ReplicationServerConfig::default()
    };
    let repl_srv = ReplicationServer::start(primary_db.clone(), rcfg).expect("start repl");

    // Wrong token is rejected loudly with 28P01.
    let bad_standby_path = dir.path().join("bad_token.pga");
    let mut bad_scfg = StandbyConfig::new(repl_srv.url(), &bad_standby_path);
    bad_scfg.auth_token = Some("wrong".to_string());
    bad_scfg.reconnect_interval = Duration::from_millis(50);
    // Use direct raw handshake to assert exact 28P01 error frame.
    {
        let mut stream = std::net::TcpStream::connect(repl_srv.local_addr()).expect("connect");
        use std::io::{Read, Write};
        stream.write_all(&crate::REPL_MAGIC).expect("magic");
        let mut reply = [0u8; 8];
        stream.read_exact(&mut reply).expect("reply magic");
        crate::protocol::send_repl_frame(
            &mut stream,
            &crate::protocol::ReplFrame::Auth { token: b"wrong".to_vec() },
        )
        .expect("send bad auth");
        stream.flush().expect("flush");
        match crate::protocol::recv_repl_frame(&mut stream).expect("recv").expect("frame") {
            crate::protocol::ReplFrame::Error { sqlstate, .. } => {
                assert_eq!(sqlstate, "28P01");
            }
            other => panic!("expected auth error frame, got {other:?}"),
        }
    }
    let _ = bad_scfg;

    // 4 cumulative standby connect/disconnect cycles succeed even with max_standbys = 2.
    for i in 0..4 {
        let s_path = dir.path().join(format!("standby_{i}.pga"));
        let mut scfg = StandbyConfig::new(repl_srv.url(), &s_path);
        scfg.auth_token = Some("s3cr3t-token".to_string());
        let standby = StandbyNode::start(scfg).expect("start standby");
        standby.wait_ready(Duration::from_secs(10)).expect("standby ready");
        standby.shutdown();
        drop(standby);
        std::thread::sleep(Duration::from_millis(40));
    }

    repl_srv.shutdown().expect("stop repl");
    primary_db.close().expect("close primary");
}

#[test]
fn encrypted_primary_refuses_replication_with_0a000() {
    let dir = tempfile::tempdir().expect("tempdir");
    let primary_path = dir.path().join("enc_primary.pga");
    let opts = OpenOptions {
        encryption_key: Some(pgarbor::EncryptionKey::from_raw([0x44u8; 32])),
        ..OpenOptions::default()
    };
    let primary_db = Database::create(&primary_path, opts).expect("create enc primary");
    let err = ReplicationServer::start(primary_db.clone(), ReplicationServerConfig::default())
        .err()
        .expect("encrypted replication must fail closed");
    assert_eq!(err.sqlstate.code(), "0A000");
    primary_db.close().expect("close");
}
