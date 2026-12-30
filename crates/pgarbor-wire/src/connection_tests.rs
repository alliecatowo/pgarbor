// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
use super::*;

#[test]
fn fatal_state_preserves_state_and_sets_fatal_severity() {
    let error = fatal_state(SqlState(*b"57P03"), "the database system is shutting down");
    assert_eq!(error.sqlstate.code(), "57P03");
    assert_eq!(error.severity, Severity::Fatal);
    assert_eq!(error.message, "the database system is shutting down");
}


#[cfg(test)]
mod duplex_e2e {
    use super::*;
    use crate::buf::MsgReader;
    fn frame(bytes: &mut Vec<u8>, tag: u8, body: &[u8]) {
        bytes.push(tag);bytes.extend_from_slice(&((body.len()+4) as u32).to_be_bytes());bytes.extend_from_slice(body);
    }
    fn startup() -> Vec<u8> {
        let mut body=196608u32.to_be_bytes().to_vec();
        body.extend_from_slice(b"user\0postgres\0database\0postgres\0\0");
        let mut data=((body.len()+4) as u32).to_be_bytes().to_vec();data.extend(body);data
    }
    fn query(bytes: &mut Vec<u8>, sql: &str) {let mut body=sql.as_bytes().to_vec();body.push(0);frame(bytes,b'Q',&body);}
    fn exchange(mut input: Vec<u8>) -> Vec<(u8,Vec<u8>)> {
        frame(&mut input,b'X',&[]);
        let db=pgarbor::Database::in_memory().expect("database");
        let shared=crate::shared::Shared::new(db,crate::ServerConfig::loopback("main"));
        let (stream,output)=crate::transport::scripted(input);
        run_connection(&shared,stream).expect("wire connection");
        let bytes=output.lock().expect("output").clone();let mut at=0;let mut frames=Vec::new();
        while at<bytes.len() {
            assert!(bytes.len()-at>=5);let tag=bytes[at];
            let n=u32::from_be_bytes(bytes[at+1..at+5].try_into().expect("length")) as usize;
            assert!(n>=4 && at+1+n<=bytes.len());frames.push((tag,bytes[at+5..at+1+n].to_vec()));at+=1+n;
        }
        frames
    }
    fn rows(frames: &[(u8,Vec<u8>)]) -> Vec<Vec<Option<String>>> {
        frames.iter().filter(|f|f.0==b'D').map(|(_,b)| {
            let mut r=MsgReader::new(b);let n=r.read_i16().expect("fields");assert!(n>=0);
            let row=(0..n).map(|_|{let n=r.read_i32().expect("length");if n==-1 {None} else {assert!(n>=0);Some(std::str::from_utf8(r.take(n as usize).expect("value")).expect("UTF8").to_owned())}}).collect();r.finish().expect("end");row
        }).collect()
    }
    fn no_errors(frames: &[(u8,Vec<u8>)]) {assert!(!frames.iter().any(|f|f.0==b'E'),"errors: {frames:?}");}
    #[test]
    fn fresh_show_begin_rollback_and_select_over_wire_session() {
        let mut input=startup();
        for sql in ["SHOW server_version","CREATE TABLE t(id int)","BEGIN","INSERT INTO t VALUES(1)","ROLLBACK","SELECT count(*) FROM t"] {query(&mut input,sql);}
        let out=exchange(input);no_errors(&out);
        assert_eq!(rows(&out),vec![vec![Some("18.7".into())],vec![Some("0".into())]]);
        assert!(out.iter().any(|(t,b)|*t==b'Z' && b==b"T"));
        assert_eq!(out.iter().filter(|f|f.0==b'Z').count(),7);
    }
    #[test]
    fn update_delete_and_information_schema_over_wire_session() {
        let mut input=startup();
        for sql in ["CREATE TABLE t(id int primary key,v text)","INSERT INTO t VALUES(1,'a'),(2,'b')","UPDATE t SET v=v || '!' WHERE id=1","DELETE FROM t WHERE id=2","SELECT v FROM t ORDER BY id","SELECT table_name FROM information_schema.tables WHERE table_schema='public'"] {query(&mut input,sql);}
        let out=exchange(input);no_errors(&out);
        assert_eq!(rows(&out),vec![vec![Some("a!".into())],vec![Some("t".into())]]);
        assert!(out.iter().any(|(t,b)|*t==b'C' && b==b"UPDATE 1\0"));
        assert!(out.iter().any(|(t,b)|*t==b'C' && b==b"DELETE 1\0"));
    }
    #[test]
    fn extended_text_parameter_uses_real_bind_execute_sync() {
        let mut input=startup();
        frame(&mut input,b'P',b"\0SELECT $1::int + 1\0\0\0");
        frame(&mut input,b'B',b"\0\0\0\0\0\x01\0\0\0\x0241\0\0");
        frame(&mut input,b'D',b"P\0");
        frame(&mut input,b'E',b"\0\0\0\0\0");
        frame(&mut input,b'S',b"");
        let out=exchange(input);no_errors(&out);
        assert_eq!(rows(&out),vec![vec![Some("42".into())]]);
        assert_eq!(out.iter().filter(|f|f.0==b'Z').count(),2);
        for tag in *b"12TDC" {assert!(out.iter().any(|f|f.0==tag));}
    }
    #[test]
    fn pipelined_extended_update_error_skip_and_notify_over_wire() {
        let mut input = startup();
        for sql in [
            "CREATE TABLE b11_w (id int PRIMARY KEY, b int NOT NULL)",
            "INSERT INTO b11_w VALUES (1, 10), (2, 20)",
            "LISTEN b11_ch",
        ] {
            query(&mut input, sql);
        }
        let mut p_body = b"\0UPDATE b11_w SET b = b + 1 WHERE id = $1\0\x00\x01".to_vec();
        p_body.extend_from_slice(&23u32.to_be_bytes());
        frame(&mut input, b'P', &p_body);
        frame(&mut input, b'B', b"\0\0\0\0\0\x01\0\0\0\x011\0\0");
        frame(&mut input, b'E', b"\0\0\0\0\0");
        frame(&mut input, b'P', b"\0NOTIFY b11_ch, 'hi'\0\0\0");
        frame(&mut input, b'B', b"\0\0\0\0\0\0\0\0");
        frame(&mut input, b'E', b"\0\0\0\0\0");
        frame(&mut input, b'S', b"");
        // Error followed by ignored Execute before Sync.
        frame(&mut input, b'P', b"\0SELECT 1/0\0\0\0");
        frame(&mut input, b'B', b"\0\0\0\0\0\0\0\0");
        frame(&mut input, b'E', b"\0\0\0\0\0");
        frame(&mut input, b'E', b"\0\0\0\0\0");
        frame(&mut input, b'S', b"");
        query(&mut input, "SELECT b FROM b11_w WHERE id = 1");

        let out = exchange(input);
        assert!(
            out.iter().any(|(t, b)| *t == b'A' && b.windows(6).any(|w| w == b"b11_ch")),
            "notification must be delivered before ReadyForQuery on Sync"
        );
        assert_eq!(rows(&out), vec![vec![Some("11".into())]]);
        assert_eq!(out.iter().filter(|(t, _)| *t == b'E').count(), 1, "only 1/0 should error");
    }

    #[test]
    fn metrics_audit_pool_and_quota_hook_enforced_in_connection() {
        let dir = tempfile::tempdir().expect("tempdir");
        let audit_path = dir.path().join("audit.jsonl");
        let audit = Arc::new(crate::audit_log::AuditLog::open(&audit_path).expect("audit"));
        let metrics = Arc::new(crate::metrics::MetricsRegistry::new());
        let pool = crate::pool::ConnectionPool::new_with_reset(
            crate::pool::PoolConfig {
                mode: crate::pool::PoolMode::Session,
                max_backends: 1,
                max_waiters: 1,
                wait_timeout: std::time::Duration::from_millis(50),
                reset_sql: crate::pool::DEFAULT_RESET_SQL.into(),
            },
            vec![crate::pool::PoolSlot { id: 0 }],
            Some(Arc::new(|_, _| Ok(()))),
        ).expect("pool");
        let db = pgarbor::Database::in_memory().expect("db");
        let mut cfg = crate::ServerConfig::loopback("main");
        cfg.branch_id = Some(db.engine().branches().get(&pgarbor::BranchRef::name("main")).expect("main").id);
        cfg.auth = crate::config::AuthPolicy::Password;
        cfg.metrics = Some(Arc::clone(&metrics));
        cfg.audit_log = Some(Arc::clone(&audit));
        cfg.pool = Some(Arc::new(pool.clone()));
        let shared = crate::shared::Shared::new(db.clone(), cfg.clone());
        // Failed auth increments metrics and writes auth_failed audit event.
        let mut bad_input = startup();
        frame(&mut bad_input, b'p', b"wrong\0");
        let (stream, _out) = crate::transport::scripted(bad_input);
        assert!(run_connection(&shared, stream).is_err());
        assert_eq!(metrics.auth_failures_total(), 1);
        assert_eq!(metrics.errors_total(), 1);
        // Trust connection succeeds, audits auth_ok, and exhausts pool while held.
        let _held = pool.acquire().expect("hold only slot");
        let mut trust_cfg = cfg.clone();
        trust_cfg.auth = crate::config::AuthPolicy::Trust;
        let trust_shared = crate::shared::Shared::new(db.clone(), trust_cfg.clone());
        let mut ok_input = startup();
        frame(&mut ok_input, b'X', &[]);
        let (s2, out2) = crate::transport::scripted(ok_input);
        run_connection(&trust_shared, s2).expect("pool timeout returns fatal");
        assert!(out2.lock().expect("out").windows(6).any(|w| w == b"C53300"), "expected 53300 pool timeout");
        drop(_held);
        assert_eq!(pool.stats().snapshot().resets_total, 1);
        // Branch session check enforces 53100 DISK_FULL.
        let mut q_cfg = trust_cfg;
        q_cfg.branch_session_check = Some(Arc::new(|_| Err(PgError::new(SqlState::DISK_FULL, "quota exceeded"))));
        let q_shared = crate::shared::Shared::new(db, q_cfg);
        let mut q_input = startup();
        frame(&mut q_input, b'X', &[]);
        let (s3, out3) = crate::transport::scripted(q_input);
        run_connection(&q_shared, s3).expect("quota check returns fatal");
        assert!(out3.lock().expect("out").windows(6).any(|w| w == b"C53100"), "expected 53100 disk_full");
        let report = crate::audit_log::verify_chain(&audit_path).expect("verify");
        assert!(report.valid && report.records >= 2, "{report:?}");
    }

    #[test]
    fn wire_queries_update_prometheus_metrics_and_errors() {
        let metrics = Arc::new(crate::metrics::MetricsRegistry::new());
        let db = pgarbor::Database::in_memory().expect("db");
        let mut cfg = crate::ServerConfig::loopback("main");
        cfg.metrics = Some(Arc::clone(&metrics));
        let shared = crate::shared::Shared::new(db, cfg);
        let mut input = startup();
        query(&mut input, "SELECT 1");
        query(&mut input, "SELECT 1/0");
        frame(&mut input, b'P', b"\0SELECT $1::int + 1\0\0\0");
        frame(&mut input, b'B', b"\0\0\0\0\0\x01\0\0\0\x0241\0\0");
        frame(&mut input, b'E', b"\0\0\0\0\0");
        frame(&mut input, b'S', b"");
        frame(&mut input, b'P', b"\0SELECT 1/0\0\0\0");
        frame(&mut input, b'B', b"\0\0\0\0\0\0\0\0");
        frame(&mut input, b'E', b"\0\0\0\0\0");
        frame(&mut input, b'S', b"");
        frame(&mut input, b'X', &[]);
        let (stream, out) = crate::transport::scripted(input);
        run_connection(&shared, stream).expect("run wire connection");
        let bytes = out.lock().expect("out");
        assert!(bytes.windows(6).any(|w| w == b"C22012"), "expected division by zero error");

        // Simple SELECT 1, simple SELECT 1/0, and extended SELECT $1::int + 1 execute (3);
        // extended SELECT 1/0 fails during Bind before Execute, still incrementing errors_total.
        assert_eq!(metrics.queries_total(), 3);
        assert_eq!(metrics.errors_total(), 2);
        let prom = metrics.render_prometheus();
        assert!(prom.contains("pgarbor_queries_total 3\n"), "{prom}");
        assert!(prom.contains("pgarbor_query_duration_seconds_count 3\n"), "{prom}");
        assert!(prom.contains("pgarbor_errors_total 2\n"), "{prom}");
    }

    #[test]
    fn transaction_pool_interleaves_two_clients_on_single_slot() {
        use std::io::{Read, Write};
        use std::net::TcpStream;
        use std::time::Duration;

        fn read_until_ready(stream: &mut TcpStream) -> Vec<(u8, Vec<u8>)> {
            let mut frames = Vec::new();
            loop {
                let mut hdr = [0u8; 5];
                stream.read_exact(&mut hdr).expect("read header");
                let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize - 4;
                let mut body = vec![0u8; len];
                stream.read_exact(&mut body).expect("read body");
                let tag = hdr[0];
                frames.push((tag, body));
                if tag == b'Z' {
                    return frames;
                }
            }
        }

        fn send_simple(stream: &mut TcpStream, sql: &str) -> Vec<(u8, Vec<u8>)> {
            let mut buf = Vec::new();
            query(&mut buf, sql);
            stream.write_all(&buf).expect("write query");
            stream.flush().expect("flush");
            read_until_ready(stream)
        }

        let pool = crate::pool::ConnectionPool::new_with_reset(
            crate::pool::PoolConfig {
                mode: crate::pool::PoolMode::Transaction,
                max_backends: 1,
                max_waiters: 4,
                wait_timeout: Duration::from_secs(2),
                reset_sql: crate::pool::DEFAULT_RESET_SQL.into(),
            },
            vec![crate::pool::PoolSlot { id: 0 }],
            Some(Arc::new(|_, _| Ok(()))),
        ).expect("pool");
        let db = pgarbor::Database::in_memory().expect("db");
        let mut cfg = crate::ServerConfig::loopback("main");
        cfg.auth = crate::config::AuthPolicy::Trust;
        cfg.pool = Some(Arc::new(pool.clone()));
        let server = crate::server::Server::start(db, cfg).expect("start server");
        let addr = server.tcp_addr().expect("tcp addr");

        let connect = || {
            let mut s = TcpStream::connect(addr).expect("connect");
            s.set_read_timeout(Some(Duration::from_secs(3))).expect("timeout");
            s.write_all(&startup()).expect("startup");
            s.flush().expect("flush startup");
            let ready = read_until_ready(&mut s);
            assert_eq!(ready.last().map(|(t, b)| (*t, b.as_slice())), Some((b'Z', &b"I"[..])));
            s
        };

        let mut c1 = connect();
        let mut c2 = connect();

        // Client 1 opens a transaction and holds the single pool slot.
        let begin_out = send_simple(&mut c1, "BEGIN");
        no_errors(&begin_out);
        assert_eq!(begin_out.last().map(|(t, b)| (*t, b.as_slice())), Some((b'Z', &b"T"[..])));
        assert_eq!(pool.stats().snapshot().active, 1);

        // Client 2 runs SELECT 2 while client 1 holds the slot; it waits until COMMIT.
        let c2_thread = std::thread::spawn(move || {
            let out = send_simple(&mut c2, "SELECT 2");
            no_errors(&out);
            assert_eq!(rows(&out), vec![vec![Some("2".into())]]);
            c2
        });
        assert!(pool.wait_for_waiters(1, Duration::from_secs(2)), "client 2 should wait for slot");

        let commit_out = send_simple(&mut c1, "COMMIT");
        no_errors(&commit_out);
        assert_eq!(commit_out.last().map(|(t, b)| (*t, b.as_slice())), Some((b'Z', &b"I"[..])));

        let mut c2 = c2_thread.join().expect("client 2 finished without timeout");

        // Both clients remain connected and interleave autocommit queries on the 1-slot pool.
        for (sql1, val1, sql2, val2) in [
            ("SELECT 10", "10", "SELECT 20", "20"),
            ("SELECT 30", "30", "SELECT 40", "40"),
        ] {
            let out1 = send_simple(&mut c1, sql1);
            no_errors(&out1);
            assert_eq!(rows(&out1), vec![vec![Some(val1.into())]]);
            let out2 = send_simple(&mut c2, sql2);
            no_errors(&out2);
            assert_eq!(rows(&out2), vec![vec![Some(val2.into())]]);
        }

        let mut term = Vec::new();
        frame(&mut term, b'X', &[]);
        let _ = c1.write_all(&term);
        let _ = c2.write_all(&term);
        drop(c1);
        drop(c2);
        server.shutdown().expect("shutdown");

        let snap = pool.stats().snapshot();
        assert_eq!(snap.timeouts_total, 0);
        assert_eq!(snap.active, 0);
        assert_eq!(snap.idle, 1);
        assert!(snap.resets_total >= 6, "expected reset on each Idle ReadyForQuery, got {snap:?}");
    }

    #[test]
    fn transaction_pool_resets_session_state_and_temp_tables_between_txns() {
        let pool = crate::pool::ConnectionPool::new(
            crate::pool::PoolConfig {
                mode: crate::pool::PoolMode::Transaction,
                max_backends: 1,
                max_waiters: 4,
                wait_timeout: std::time::Duration::from_secs(2),
                reset_sql: crate::pool::DEFAULT_RESET_SQL.into(),
            },
            vec![crate::pool::PoolSlot { id: 0 }],
        )
        .expect("pool without fake reset hook");
        let db = pgarbor::Database::in_memory().expect("db");
        let mut cfg = crate::ServerConfig::loopback("main");
        cfg.pool = Some(Arc::new(pool.clone()));
        let shared = crate::shared::Shared::new(db, cfg);

        let mut input = startup();
        // Txn 1 mutates work_mem and creates a temp table.
        query(&mut input, "BEGIN; SET work_mem = '128MB'; CREATE TEMP TABLE tmp_pool_leak(x int); COMMIT;");
        // Txn 2 must observe reset work_mem and no leaked temp table.
        query(&mut input, "SHOW work_mem");
        query(&mut input, "SELECT * FROM tmp_pool_leak");
        frame(&mut input, b'X', &[]);

        let (stream, out) = crate::transport::scripted(input);
        run_connection(&shared, stream).expect("run wire connection");
        let bytes = out.lock().expect("out").clone();
        let mut at = 0;
        let mut frames = Vec::new();
        while at < bytes.len() {
            let tag = bytes[at];
            let n = u32::from_be_bytes(bytes[at + 1..at + 5].try_into().expect("len")) as usize;
            frames.push((tag, bytes[at + 5..at + 1 + n].to_vec()));
            at += 1 + n;
        }
        let work_mem_rows = rows(&frames);
        assert_eq!(work_mem_rows.len(), 1, "expected one SHOW work_mem row, got {frames:?}");
        assert_ne!(
            work_mem_rows[0][0].as_deref(),
            Some("128MB"),
            "work_mem leaked across transaction pool boundary"
        );
        assert!(
            frames.iter().any(|(t, b)| *t == b'E' && b.windows(6).any(|w| w == b"C42P01")),
            "expected 42P01 because tmp_pool_leak must be dropped by DISCARD ALL, got {frames:?}"
        );
        let snap = pool.stats().snapshot();
        assert!(snap.resets_total >= 3, "expected real resets counted, got {snap:?}");
    }

    #[test]
    fn session_pool_without_reset_fn_does_not_fake_resets_total() {
        let pool = crate::pool::ConnectionPool::new(
            crate::pool::PoolConfig {
                mode: crate::pool::PoolMode::Session,
                max_backends: 1,
                max_waiters: 1,
                wait_timeout: std::time::Duration::from_millis(200),
                reset_sql: crate::pool::DEFAULT_RESET_SQL.into(),
            },
            vec![crate::pool::PoolSlot { id: 0 }],
        )
        .expect("pool");
        let db = pgarbor::Database::in_memory().expect("db");
        let mut cfg = crate::ServerConfig::loopback("main");
        cfg.pool = Some(Arc::new(pool.clone()));
        let shared = crate::shared::Shared::new(db, cfg);
        let mut input = startup();
        query(&mut input, "SELECT 1");
        frame(&mut input, b'X', &[]);
        let (stream, _out) = crate::transport::scripted(input);
        run_connection(&shared, stream).expect("run");
        assert_eq!(pool.stats().snapshot().resets_total, 0);
    }

    #[test]
    fn server_masking_masks_non_exempt_roles_and_exempts_admin_over_tcp() {
        use std::io::{Read, Write};
        use std::net::TcpStream;
        use std::time::Duration;

        fn read_until_ready(stream: &mut TcpStream) -> Vec<(u8, Vec<u8>)> {
            let mut frames = Vec::new();
            loop {
                let mut hdr = [0u8; 5];
                stream.read_exact(&mut hdr).expect("read header");
                let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize - 4;
                let mut body = vec![0u8; len];
                stream.read_exact(&mut body).expect("read body");
                let tag = hdr[0];
                frames.push((tag, body));
                if tag == b'Z' {
                    return frames;
                }
            }
        }

        fn send_simple(stream: &mut TcpStream, sql: &str) -> Vec<(u8, Vec<u8>)> {
            let mut buf = Vec::new();
            query(&mut buf, sql);
            stream.write_all(&buf).expect("write query");
            stream.flush().expect("flush");
            read_until_ready(stream)
        }

        let db = pgarbor::Database::in_memory().expect("db");
        {
            let mut seed = db.session("main", Default::default()).expect("seed");
            seed.simple_query(
                "CREATE ROLE analyst LOGIN; \
                 CREATE ROLE admin LOGIN; \
                 CREATE TABLE users (id int, email text, ssn text); \
                 INSERT INTO users VALUES (1, 'alice@example.com', '123-45-6789'); \
                 GRANT SELECT ON users TO analyst, admin;",
            )
            .expect("seed schema");
            seed.close();
        }

        let mut registry = pgarbor::MaskRegistry::new();
        registry.register(
            pgarbor::MaskPolicy::new("public", "users", "email", pgarbor::MaskRule::Email)
                .with_exempt_role("admin"),
        );
        registry.register(
            pgarbor::MaskPolicy::new("public", "users", "ssn", pgarbor::MaskRule::Last4)
                .with_exempt_role("admin"),
        );

        let mut cfg = crate::ServerConfig::loopback("main")
            .with_masking(crate::config::ServerMasking {
                registry: Arc::new(registry),
                salt: b"wire-masking-test-salt".to_vec(),
            });
        cfg.auth = crate::config::AuthPolicy::Trust;
        let server = crate::server::Server::start(db, cfg).expect("start server");
        let addr = server.tcp_addr().expect("tcp addr");

        let connect_as = |user: &str| {
            let mut s = TcpStream::connect(addr).expect("connect");
            s.set_read_timeout(Some(Duration::from_secs(3))).expect("timeout");
            let mut body = 196608u32.to_be_bytes().to_vec();
            body.extend_from_slice(format!("user\0{user}\0database\0postgres\0\0").as_bytes());
            let mut pkt = ((body.len() + 4) as u32).to_be_bytes().to_vec();
            pkt.extend(body);
            s.write_all(&pkt).expect("startup");
            s.flush().expect("flush");
            let ready = read_until_ready(&mut s);
            assert_eq!(ready.last().map(|(t, b)| (*t, b.as_slice())), Some((b'Z', &b"I"[..])));
            s
        };

        let mut analyst = connect_as("analyst");
        let analyst_out = send_simple(&mut analyst, "SELECT email, ssn FROM users WHERE id = 1");
        no_errors(&analyst_out);
        assert_eq!(
            rows(&analyst_out),
            vec![vec![Some("a***@example.com".into()), Some("*******6789".into())]]
        );
        let mut term = Vec::new();
        frame(&mut term, b'X', &[]);
        let _ = analyst.write_all(&term);

        let mut admin = connect_as("admin");
        let admin_out = send_simple(&mut admin, "SELECT email, ssn FROM users WHERE id = 1");
        no_errors(&admin_out);
        assert_eq!(
            rows(&admin_out),
            vec![vec![Some("alice@example.com".into()), Some("123-45-6789".into())]]
        );
        let _ = admin.write_all(&term);

        server.shutdown().expect("shutdown");
    }

    #[test]
    fn log_connections_and_disconnections_silent_by_default() {
        let mut input = startup();
        query(&mut input, "SELECT 1");
        frame(&mut input, b'X', &[]);
        let db = pgarbor::Database::in_memory().expect("database");
        let logs = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = std::sync::Arc::clone(&logs);
        db.on_server_log(move |msg| sink.lock().expect("lock").push(msg.to_owned()));
        let shared = crate::shared::Shared::new(db, crate::ServerConfig::loopback("main"));
        let (stream, _output) = crate::transport::scripted(input);
        run_connection(&shared, stream).expect("wire connection");
        assert!(logs.lock().expect("lock").is_empty());
    }

    #[test]
    fn log_connections_all_and_disconnections_emit_pg_lines() {
        let mut input = startup();
        query(&mut input, "SELECT 1");
        frame(&mut input, b'X', &[]);
        let opts = pgarbor::OpenOptions {
            settings: vec![
                ("log_connections".to_owned(), "all".to_owned()),
                ("log_disconnections".to_owned(), "on".to_owned()),
            ],
            ..pgarbor::OpenOptions::default()
        };
        let path = std::env::temp_dir().join(format!("pgarbor-wire-log-{}.pga", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = pgarbor::Database::create(&path, opts).expect("database");
        let logs = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = std::sync::Arc::clone(&logs);
        db.on_server_log(move |msg| sink.lock().expect("lock").push(msg.to_owned()));
        let shared = crate::shared::Shared::new(db, crate::ServerConfig::loopback("main"));
        let (stream, _output) = crate::transport::scripted(input);
        run_connection(&shared, stream).expect("wire connection");
        let _ = std::fs::remove_file(&path);
        let out = logs.lock().expect("lock").clone();
        assert!(out.iter().any(|l| l.starts_with("LOG:  connection received: ")), "got: {out:?}");
        assert!(out.iter().any(|l| l.starts_with("LOG:  connection authenticated: identity=\"postgres\"")), "got: {out:?}");
        assert!(out.iter().any(|l| l.starts_with("LOG:  connection authorized: user=postgres database=postgres")), "got: {out:?}");
        assert!(out.iter().any(|l| l.starts_with("LOG:  connection ready: setup time: total=")), "got: {out:?}");
        assert!(out.iter().any(|l| l.starts_with("LOG:  disconnection: session time: ") && l.contains("user=postgres database=postgres")), "got: {out:?}");
    }

    #[test]
    fn log_connections_bool_on_omits_setup_durations() {
        let mut input = startup();
        query(&mut input, "SELECT 1");
        frame(&mut input, b'X', &[]);
        let opts = pgarbor::OpenOptions {
            settings: vec![("log_connections".to_owned(), "on".to_owned())],
            ..pgarbor::OpenOptions::default()
        };
        let path = std::env::temp_dir().join(format!("pgarbor-wire-log-on-{}.pga", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = pgarbor::Database::create(&path, opts).expect("database");
        let logs = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = std::sync::Arc::clone(&logs);
        db.on_server_log(move |msg| sink.lock().expect("lock").push(msg.to_owned()));
        let shared = crate::shared::Shared::new(db, crate::ServerConfig::loopback("main"));
        let (stream, _output) = crate::transport::scripted(input);
        run_connection(&shared, stream).expect("wire connection");
        let _ = std::fs::remove_file(&path);
        let out = logs.lock().expect("lock").clone();
        assert!(out.iter().any(|l| l.starts_with("LOG:  connection received: ")), "got: {out:?}");
        assert!(out.iter().any(|l| l.starts_with("LOG:  connection authenticated: ")), "got: {out:?}");
        assert!(out.iter().any(|l| l.starts_with("LOG:  connection authorized: ")), "got: {out:?}");
        assert!(!out.iter().any(|l| l.starts_with("LOG:  connection ready: ")), "got: {out:?}");
        assert!(!out.iter().any(|l| l.starts_with("LOG:  disconnection: ")), "got: {out:?}");
    }

    #[test]
    fn log_hostname_off_uses_raw_ip_and_on_handles_loopback_cleanly() {
        let local = crate::transport::PeerInfo { addr: None, is_unix: true };
        assert_eq!(format_peer_host(&local, false), "host=[local]");
        assert_eq!(format_peer_host(&local, true), "host=[local]");

        let v4 = crate::transport::PeerInfo {
            addr: Some("127.0.0.1:5432".parse().expect("addr")),
            is_unix: false,
        };
        assert_eq!(format_peer_host(&v4, false), "host=127.0.0.1 port=5432");
        let v4_on = format_peer_host(&v4, true);
        assert!(v4_on.starts_with("host=") && v4_on.ends_with(" port=5432"), "got: {v4_on}");

        let v6 = crate::transport::PeerInfo {
            addr: Some("[::1]:5433".parse().expect("addr")),
            is_unix: false,
        };
        assert_eq!(format_peer_host(&v6, false), "host=::1 port=5433");
        let v6_on = format_peer_host(&v6, true);
        assert!(v6_on.starts_with("host=") && v6_on.ends_with(" port=5433"), "got: {v6_on}");

        let sample_hosts = "# comment\n127.0.0.1\tlocalhost.localdomain localhost\n::1 ip6-localhost\n";
        assert_eq!(
            lookup_hosts_content(sample_hosts, "127.0.0.1".parse().expect("ip")),
            Some("localhost.localdomain".to_owned())
        );
        assert_eq!(
            lookup_hosts_content(sample_hosts, "::ffff:127.0.0.1".parse().expect("ip")),
            Some("localhost.localdomain".to_owned())
        );
        assert_eq!(
            lookup_hosts_content(sample_hosts, "::1".parse().expect("ip")),
            Some("ip6-localhost".to_owned())
        );
        assert_eq!(
            lookup_hosts_content(sample_hosts, "192.0.2.99".parse().expect("ip")),
            None
        );
    }

    fn repl_startup() -> Vec<u8> {
        let mut body = 196608u32.to_be_bytes().to_vec();
        body.extend_from_slice(b"user\0postgres\0database\0postgres\0replication\0database\0\0");
        let mut data = ((body.len() + 4) as u32).to_be_bytes().to_vec();
        data.extend(body);
        data
    }

    fn error_field(body: &[u8], code: u8) -> Option<String> {
        let mut i = 0;
        while i < body.len() && body[i] != 0 {
            let tag = body[i];
            i += 1;
            let end = body[i..].iter().position(|&b| b == 0)? + i;
            if tag == code {
                return std::str::from_utf8(&body[i..end]).ok().map(str::to_owned);
            }
            i = end + 1;
        }
        None
    }

    #[test]
    fn log_replication_commands_silent_by_default() {
        let mut input = repl_startup();
        query(&mut input, "IDENTIFY_SYSTEM");
        frame(&mut input, b'X', &[]);
        let db = pgarbor::Database::in_memory().expect("database");
        let logs = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = std::sync::Arc::clone(&logs);
        db.on_server_log(move |msg| sink.lock().expect("lock").push(msg.to_owned()));
        let shared = crate::shared::Shared::new(db, crate::ServerConfig::loopback("main"));
        let (stream, _output) = crate::transport::scripted(input);
        run_connection(&shared, stream).expect("wire connection");
        assert!(logs.lock().expect("lock").is_empty());
    }

    #[test]
    fn log_replication_commands_emits_escaped_command() {
        let mut input = repl_startup();
        query(&mut input, "IDENTIFY_SYSTEM");
        query(&mut input, "SHOW wal_level\r\nforged");
        frame(&mut input, b'X', &[]);
        let opts = pgarbor::OpenOptions {
            settings: vec![("log_replication_commands".to_owned(), "on".to_owned())],
            ..pgarbor::OpenOptions::default()
        };
        let path = std::env::temp_dir().join(format!("pgarbor-wire-repl-log-{}.pga", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = pgarbor::Database::create(&path, opts).expect("database");
        let logs = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = std::sync::Arc::clone(&logs);
        db.on_server_log(move |msg| sink.lock().expect("lock").push(msg.to_owned()));
        let shared = crate::shared::Shared::new(db, crate::ServerConfig::loopback("main"));
        let (stream, _output) = crate::transport::scripted(input);
        run_connection(&shared, stream).expect("wire connection");
        let _ = std::fs::remove_file(&path);
        let out = logs.lock().expect("lock").clone();
        assert!(out.iter().any(|l| l == "LOG:  received replication command: IDENTIFY_SYSTEM"), "got: {out:?}");
        assert!(
            out.iter().any(|l| l == r"LOG:  received replication command: SHOW wal_level\r\nforged"),
            "got: {out:?}"
        );
        assert!(out.iter().all(|l| !l.chars().any(char::is_control)), "raw control char in {out:?}");
    }

    #[test]
    fn exit_on_error_default_off_continues_after_error() {
        let mut input = startup();
        query(&mut input, "SELECT 1/0");
        query(&mut input, "SELECT 42");
        let out = exchange(input);
        let errs: Vec<_> = out.iter().filter(|(t, _)| *t == b'E').collect();
        assert_eq!(errs.len(), 1, "frames: {out:?}");
        assert_eq!(error_field(&errs[0].1, b'S').as_deref(), Some("ERROR"));
        assert_eq!(error_field(&errs[0].1, b'C').as_deref(), Some("22012"));
        assert_eq!(rows(&out), vec![vec![Some("42".into())]]);
        assert_eq!(out.iter().filter(|(t, _)| *t == b'Z').count(), 3);
    }

    #[test]
    fn exit_on_error_on_emits_fatal_and_terminates_simple_and_extended() {
        // Simple query path
        let mut simple = startup();
        query(&mut simple, "SET exit_on_error = on");
        query(&mut simple, "SELECT 1/0");
        query(&mut simple, "SELECT 42");
        let out = exchange(simple);
        let err_pos = out.iter().position(|(t, _)| *t == b'E').expect("error frame");
        assert_eq!(error_field(&out[err_pos].1, b'S').as_deref(), Some("FATAL"));
        assert_eq!(error_field(&out[err_pos].1, b'C').as_deref(), Some("22012"));
        assert!(!out[err_pos + 1..].iter().any(|(t, _)| *t == b'Z'), "no ReadyForQuery after FATAL: {out:?}");
        assert!(rows(&out).is_empty(), "SELECT 42 must not run after FATAL: {out:?}");

        // Extended query path
        let mut ext = startup();
        query(&mut ext, "SET exit_on_error = on");
        frame(&mut ext, b'P', b"\0SELECT 1/0\0\0\0");
        frame(&mut ext, b'B', b"\0\0\0\0\0\0\0\0");
        frame(&mut ext, b'E', b"\0\0\0\0\0");
        frame(&mut ext, b'S', b"");
        query(&mut ext, "SELECT 42");
        let out = exchange(ext);
        let err_pos = out.iter().position(|(t, _)| *t == b'E').expect("error frame");
        assert_eq!(error_field(&out[err_pos].1, b'S').as_deref(), Some("FATAL"));
        assert_eq!(error_field(&out[err_pos].1, b'C').as_deref(), Some("22012"));
        assert!(!out[err_pos + 1..].iter().any(|(t, _)| *t == b'Z'), "no ReadyForQuery after FATAL: {out:?}");
        assert!(rows(&out).is_empty(), "SELECT 42 must not run after FATAL: {out:?}");
    }
}
