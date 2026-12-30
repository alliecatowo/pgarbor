use crate::support::{open_main, rows};
use pgarbor_types::Datum;

#[test]
fn sslinfo_extension_end_to_end_parity() {
    use pgarbor::{BranchRef, Database, SessionOptions};
    use pgarbor_common::serverstats::TlsStats;

    let db = Database::in_memory().expect("in-memory db");
    let mut plain = db
        .session("main", SessionOptions { client_port: Some(54322), ..SessionOptions::default() })
        .expect("plaintext session");
    plain.simple_query("CREATE EXTENSION sslinfo;").expect("create extension sslinfo");

    assert_eq!(
        rows(
            &mut plain,
            "SELECT e.extname, e.extversion, a.comment \
               FROM pg_extension e \
               JOIN pg_available_extensions a ON a.name = e.extname \
              WHERE e.extname = 'sslinfo'"
        ),
        vec![vec![
            Datum::text("sslinfo"),
            Datum::text("1.2"),
            Datum::text("information about SSL certificates"),
        ]]
    );

    // Plaintext TCP session reports no SSL and NULL details.
    assert_eq!(
        rows(
            &mut plain,
            "SELECT ssl_is_used(), ssl_version(), ssl_cipher(), ssl_client_cert_present(), \
                    ssl_client_serial(), ssl_client_dn(), ssl_issuer_dn(), \
                    ssl_client_dn_field('CN'), ssl_issuer_field('CN')"
        ),
        vec![vec![
            Datum::Bool(false),
            Datum::Null,
            Datum::Null,
            Datum::Bool(false),
            Datum::Null,
            Datum::Null,
            Datum::Null,
            Datum::Null,
            Datum::Null,
        ]]
    );
    assert!(rows(&mut plain, "SELECT * FROM ssl_extension_info()").is_empty());

    // Embedded session (no client_port -> no pg_stat_ssl row) also returns false/NULL cleanly.
    let mut embedded = db.session("main", SessionOptions::default()).expect("embedded session");
    assert_eq!(
        rows(&mut embedded, "SELECT ssl_is_used(), ssl_client_cert_present(), ssl_version()"),
        vec![vec![Datum::Bool(false), Datum::Bool(false), Datum::Null]]
    );
    embedded.close();

    // Active TLS session WITHOUT client cert.
    let mut tls_no_cert = db
        .session_on_tls(
            &BranchRef::name("main"),
            SessionOptions { client_port: Some(54323), ..SessionOptions::default() },
            TlsStats {
                version: "TLSv1.3",
                cipher: "TLS_AES_256_GCM_SHA384",
                bits: 256,
                client_dn: None,
                client_serial: None,
                issuer_dn: None,
            },
        )
        .expect("tls session without cert");
    assert_eq!(
        rows(
            &mut tls_no_cert,
            "SELECT ssl_is_used(), ssl_version(), ssl_cipher(), ssl_client_cert_present(), \
                    ssl_client_serial(), ssl_client_dn(), ssl_issuer_dn(), \
                    ssl_client_dn_field('CN'), ssl_issuer_field('CN')"
        ),
        vec![vec![
            Datum::Bool(true),
            Datum::text("TLSv1.3"),
            Datum::text("TLS_AES_256_GCM_SHA384"),
            Datum::Bool(false),
            Datum::Null,
            Datum::Null,
            Datum::Null,
            Datum::Null,
            Datum::Null,
        ]]
    );
    tls_no_cert.close();

    // Active TLS session WITH client cert reports exact pg_stat_ssl values & parsed DN fields.
    let mut tls = db
        .session_on_tls(
            &BranchRef::name("main"),
            SessionOptions { client_port: Some(54324), ..SessionOptions::default() },
            TlsStats {
                version: "TLSv1.3",
                cipher: "TLS_AES_128_GCM_SHA256",
                bits: 128,
                client_dn: Some("/C=US/O=Acme/CN=alice".to_string()),
                client_serial: Some("987654321".to_string()),
                issuer_dn: Some("/O=TestCA/CN=pgarbor-test-ca".to_string()),
            },
        )
        .expect("tls session with cert");
    assert_eq!(
        rows(
            &mut tls,
            "SELECT ssl_is_used(), ssl_version(), ssl_cipher(), ssl_client_cert_present(), \
                    ssl_client_serial()::text, ssl_client_dn(), ssl_issuer_dn(), \
                    ssl_client_dn_field('CN'), ssl_client_dn_field('commonName'), \
                    ssl_client_dn_field('organizationName'), ssl_client_dn_field('OU'), \
                    ssl_issuer_field('CN'), ssl_issuer_field('organizationName')"
        ),
        vec![vec![
            Datum::Bool(true),
            Datum::text("TLSv1.3"),
            Datum::text("TLS_AES_128_GCM_SHA256"),
            Datum::Bool(true),
            Datum::text("987654321"),
            Datum::text("/C=US/O=Acme/CN=alice"),
            Datum::text("/O=TestCA/CN=pgarbor-test-ca"),
            Datum::text("alice"),
            Datum::text("alice"),
            Datum::text("Acme"),
            Datum::Null,
            Datum::text("pgarbor-test-ca"),
            Datum::text("TestCA"),
        ]]
    );
    let err = tls.simple_query("SELECT ssl_client_dn_field('notAField')").expect_err("bad field");
    assert_eq!(err.sqlstate.code(), "22023");
    assert_eq!(err.message, "invalid X.509 field name: \"notAField\"");
    let err = tls.simple_query("SELECT ssl_issuer_field('notAField')").expect_err("bad issuer field");
    assert_eq!(err.sqlstate.code(), "22023");
    assert_eq!(err.message, "invalid X.509 field name: \"notAField\"");
    tls.close();

    // Verify all 52 bundled extensions are registered.
    assert_eq!(
        rows(&mut plain, "SELECT count(*) FROM pg_available_extensions"),
        vec![vec![Datum::Int8(52)]]
    );

    plain.simple_query("DROP EXTENSION sslinfo;").expect("drop extension sslinfo");
    assert_eq!(rows(&mut plain, "SELECT count(*) FROM pg_extension WHERE extname = 'sslinfo'"), vec![vec![Datum::Int8(0)]]);
    plain.close();
}

#[test]
fn pg_buffercache_extension_end_to_end_parity() {
    let (_db, mut s) = open_main();
    s.simple_query("CREATE EXTENSION pg_buffercache;").expect("create extension pg_buffercache");

    // Extension metadata (\dx) matches PG 18.7.
    assert_eq!(
        rows(
            &mut s,
            "SELECT e.extname, e.extversion, a.comment \
               FROM pg_extension e \
               JOIN pg_available_extensions a ON a.name = e.extname \
              WHERE e.extname = 'pg_buffercache'"
        ),
        vec![vec![
            Datum::text("pg_buffercache"),
            Datum::text("1.6"),
            Datum::text("examine the shared buffer cache"),
        ]]
    );

    s.simple_query(
        "CREATE TABLE bc_t (id int PRIMARY KEY, payload text); \
         INSERT INTO bc_t SELECT g, repeat('x', 80) FROM generate_series(1, 200) g; \
         ANALYZE bc_t; \
         CREATE TEMP TABLE bc_tmp (id int); \
         CREATE VIEW bc_v AS SELECT 1 AS x;",
    )
    .expect("create pg_buffercache test objects");

    // View row count matches shared_buffers exactly.
    assert_eq!(
        rows(
            &mut s,
            "SELECT count(*) = (SELECT setting::bigint FROM pg_settings WHERE name = 'shared_buffers') \
               FROM pg_buffercache"
        ),
        vec![vec![Datum::Bool(true)]]
    );

    // Summary and usage counts are mutually consistent with the view.
    assert_eq!(
        rows(
            &mut s,
            "SELECT s.buffers_used + s.buffers_unused = (SELECT setting::bigint FROM pg_settings WHERE name = 'shared_buffers'), \
                    s.buffers_dirty <= s.buffers_used, \
                    s.buffers_pinned <= s.buffers_used, \
                    s.buffers_used > 0, \
                    s.usagecount_avg IS NOT NULL \
               FROM pg_buffercache_summary() s"
        ),
        vec![vec![
            Datum::Bool(true),
            Datum::Bool(true),
            Datum::Bool(true),
            Datum::Bool(true),
            Datum::Bool(true),
        ]]
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT count(*), \
                    sum(buffers) = (SELECT setting::bigint FROM pg_settings WHERE name = 'shared_buffers'), \
                    sum(dirty), \
                    sum(pinned) \
               FROM pg_buffercache_usage_counts()"
        ),
        vec![vec![Datum::Int8(6), Datum::Bool(true), Datum::Int8(0), Datum::Int8(0)]]
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT (SELECT count(*) FROM pg_buffercache WHERE relfilenode IS NOT NULL) = (SELECT buffers_used FROM pg_buffercache_summary()), \
                    (SELECT count(*) FROM pg_buffercache WHERE relfilenode IS NULL) = (SELECT buffers_unused FROM pg_buffercache_summary())"
        ),
        vec![vec![Datum::Bool(true), Datum::Bool(true)]]
    );

    // Our table appears in pg_buffercache with expected relfilenode.
    assert_eq!(
        rows(
            &mut s,
            "SELECT count(*) > 0 FROM pg_buffercache b \
               JOIN pg_class c ON c.relfilenode = b.relfilenode \
              WHERE c.relname = 'bc_t'"
        ),
        vec![vec![Datum::Bool(true)]]
    );

    // NUMA view/function return unsupported error cleanly.
    let err = s.simple_query("SELECT * FROM pg_buffercache_numa").expect_err("numa unsupported");
    assert_eq!(err.sqlstate.code(), "0A000");
    assert!(err.message.contains("NUMA is not supported"), "got: {}", err.message);

    // Permissions: normal role denied on view/functions; pg_monitor allowed; evict requires superuser.
    s.simple_query("CREATE ROLE bc_normal; SET ROLE bc_normal;").expect("set role bc_normal");
    for q in [
        "SELECT * FROM pg_buffercache",
        "SELECT * FROM pg_buffercache_pages() AS p (wrong int)",
        "SELECT * FROM pg_buffercache_summary()",
        "SELECT * FROM pg_buffercache_usage_counts()",
    ] {
        let err = s.simple_query(q).expect_err(q);
        assert_eq!(err.sqlstate.code(), "42501", "expected 42501 for {q}, got {err:?}");
    }
    for (q, msg) in [
        ("SELECT * FROM pg_buffercache_evict(1)", "must be superuser to use pg_buffercache_evict()"),
        ("SELECT * FROM pg_buffercache_evict_relation(1)", "must be superuser to use pg_buffercache_evict_relation()"),
        ("SELECT * FROM pg_buffercache_evict_all()", "must be superuser to use pg_buffercache_evict_all()"),
    ] {
        let err = s.simple_query(q).expect_err(q);
        assert_eq!(err.sqlstate.code(), "42501", "expected 42501 for {q}, got {err:?}");
        assert_eq!(err.message, msg);
    }
    s.simple_query("RESET ROLE; SET ROLE pg_monitor;").expect("set role pg_monitor");
    assert_eq!(rows(&mut s, "SELECT count(*) > 0 FROM pg_buffercache"), vec![vec![Datum::Bool(true)]]);
    assert_eq!(rows(&mut s, "SELECT buffers_used + buffers_unused > 0 FROM pg_buffercache_summary()"), vec![vec![Datum::Bool(true)]]);
    assert_eq!(rows(&mut s, "SELECT count(*) > 0 FROM pg_buffercache_usage_counts()"), vec![vec![Datum::Bool(true)]]);
    s.simple_query("RESET ROLE; DROP ROLE bc_normal;").expect("cleanup role");

    // STRICT NULL behavior on evict functions.
    assert_eq!(rows(&mut s, "SELECT * FROM pg_buffercache_evict(NULL)"), vec![vec![Datum::Null, Datum::Null]]);
    assert_eq!(
        rows(&mut s, "SELECT * FROM pg_buffercache_evict_relation(NULL)"),
        vec![vec![Datum::Null, Datum::Null, Datum::Null]]
    );

    // Invalid buffer IDs.
    for (id, expected) in [(-1, "bad buffer ID: -1"), (0, "bad buffer ID: 0"), (2147483647, "bad buffer ID: 2147483647")] {
        let err = s.simple_query(&format!("SELECT * FROM pg_buffercache_evict({id})")).expect_err("bad buf id");
        assert_eq!(err.sqlstate.code(), "XX000");
        assert_eq!(err.message, expected);
    }

    // Local/temp relation rejected by pg_buffercache_evict_relation.
    let err = s.simple_query("SELECT * FROM pg_buffercache_evict_relation('bc_tmp')").expect_err("temp rel");
    assert_eq!(err.sqlstate.code(), "22023");
    assert_eq!(
        err.message,
        "relation uses local buffers, pg_buffercache_evict_relation() is intended to be used for shared buffers only"
    );

    // Missing relation OID.
    let err = s.simple_query("SELECT * FROM pg_buffercache_evict_relation(999999::oid::regclass)").expect_err("missing oid");
    assert_eq!(err.sqlstate.code(), "XX000");

    // Evict happy paths.
    assert_eq!(rows(&mut s, "SELECT buffer_evicted, buffer_flushed FROM pg_buffercache_evict(1)"), vec![vec![Datum::Bool(true), Datum::Bool(false)]]);
    assert_eq!(
        rows(&mut s, "SELECT buffers_evicted > 0, buffers_flushed = 0, buffers_skipped = 0 FROM pg_buffercache_evict_relation('bc_t')"),
        vec![vec![Datum::Bool(true), Datum::Bool(true), Datum::Bool(true)]]
    );
    assert_eq!(
        rows(&mut s, "SELECT buffers_evicted = 0, buffers_flushed = 0, buffers_skipped = 0 FROM pg_buffercache_evict_relation('bc_v')"),
        vec![vec![Datum::Bool(true), Datum::Bool(true), Datum::Bool(true)]]
    );
    assert_eq!(
        rows(&mut s, "SELECT buffers_evicted = (SELECT buffers_used FROM pg_buffercache_summary()), buffers_flushed = 0, buffers_skipped = 0 FROM pg_buffercache_evict_all()"),
        vec![vec![Datum::Bool(true), Datum::Bool(true), Datum::Bool(true)]]
    );

    // DROP EXTENSION cleans up both functions and views.
    s.simple_query("DROP EXTENSION pg_buffercache;").expect("drop extension pg_buffercache");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_extension WHERE extname = 'pg_buffercache'"), vec![vec![Datum::Int8(0)]]);
    assert_eq!(
        rows(&mut s, "SELECT count(*) FROM pg_class WHERE relname IN ('pg_buffercache', 'pg_buffercache_numa')"),
        vec![vec![Datum::Int8(0)]]
    );
}

#[test]
fn pg_freespacemap_extension_end_to_end_parity() {
    let (_db, mut s) = open_main();
    s.simple_query("CREATE EXTENSION pg_freespacemap;").expect("create extension pg_freespacemap");

    // Extension metadata (\dx) matches PG 18.7 (default 1.3; 1.2 also installable).
    assert_eq!(
        rows(
            &mut s,
            "SELECT e.extname, e.extversion, a.comment \
               FROM pg_extension e \
               JOIN pg_available_extensions a ON a.name = e.extname \
              WHERE e.extname = 'pg_freespacemap'"
        ),
        vec![vec![
            Datum::text("pg_freespacemap"),
            Datum::text("1.3"),
            Datum::text("examine the free space map (FSM)"),
        ]]
    );

    s.simple_query(
        "CREATE TABLE fsm_empty (id int); \
         CREATE TABLE fsm_t (id int PRIMARY KEY, v text) WITH (fillfactor = 80); \
         INSERT INTO fsm_t SELECT g, repeat('a', 60) FROM generate_series(1, 200) g; \
         CREATE MATERIALIZED VIEW fsm_mv AS SELECT id, v FROM fsm_t; \
         CREATE SEQUENCE fsm_seq; \
         CREATE VIEW fsm_v AS SELECT 1 AS x; \
         CREATE TABLE fsm_part (id int) PARTITION BY RANGE (id); \
         CREATE INDEX fsm_part_idx ON fsm_part (id);",
    )
    .expect("create pg_freespacemap test objects");

    // Empty table has 0 rows in pg_freespace(rel) and 0 avail on block 0.
    assert!(rows(&mut s, "SELECT * FROM pg_freespace('fsm_empty'::regclass)").is_empty());
    assert_eq!(rows(&mut s, "SELECT pg_freespace('fsm_empty'::regclass, 0)"), vec![vec![Datum::Int2(0)]]);

    // Non-empty table returns consistent rows quantized to 32 bytes.
    let fsm_rows = rows(&mut s, "SELECT blkno, avail, avail = pg_freespace('fsm_t'::regclass, blkno), avail % 32 = 0 FROM pg_freespace('fsm_t'::regclass) ORDER BY blkno");
    assert!(!fsm_rows.is_empty());
    for (idx, row) in fsm_rows.iter().enumerate() {
        assert_eq!(row[0], Datum::Int8(idx as i64));
        assert_eq!(row[2], Datum::Bool(true));
        assert_eq!(row[3], Datum::Bool(true));
    }

    // Block past EOF returns 0.
    assert_eq!(rows(&mut s, "SELECT pg_freespace('fsm_t'::regclass, 99999)"), vec![vec![Datum::Int2(0)]]);

    // Index metapage (block 0) returns 0; matview and sequence succeed.
    assert_eq!(rows(&mut s, "SELECT pg_freespace('fsm_t_pkey'::regclass, 0)"), vec![vec![Datum::Int2(0)]]);
    assert!(!rows(&mut s, "SELECT * FROM pg_freespace('fsm_mv'::regclass)").is_empty());
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_freespace('fsm_seq'::regclass)"), vec![vec![Datum::Int8(1)]]);

    // Invalid block numbers -> 22023.
    for q in [
        "SELECT pg_freespace('fsm_t'::regclass, -1)",
        "SELECT pg_freespace('fsm_t'::regclass, 4294967295)",
    ] {
        let err = s.simple_query(q).expect_err(q);
        assert_eq!(err.sqlstate.code(), "22023");
        assert_eq!(err.message, "invalid block number");
    }

    // Non-storage relkinds -> 42809 with exact PG detail.
    for (q, detail) in [
        ("SELECT pg_freespace('fsm_v'::regclass, 0)", "This operation is not supported for views."),
        ("SELECT pg_freespace('fsm_v'::regclass)", "This operation is not supported for views."),
        ("SELECT pg_freespace('fsm_part'::regclass, 0)", "This operation is not supported for partitioned tables."),
        ("SELECT pg_freespace('fsm_part'::regclass)", "This operation is not supported for partitioned tables."),
        ("SELECT pg_freespace('fsm_part_idx'::regclass, 0)", "This operation is not supported for partitioned indexes."),
    ] {
        let err = s.simple_query(q).expect_err(q);
        assert_eq!(err.sqlstate.code(), "42809", "expected 42809 for {q}, got {err:?}");
        assert!(err.message.contains("does not have storage"), "got: {}", err.message);
        assert_eq!(err.detail.as_deref(), Some(detail));
    }

    // Missing relation OID -> XX000.
    let err = s.simple_query("SELECT pg_freespace(999999::oid::regclass, 0)").expect_err("missing oid");
    assert_eq!(err.sqlstate.code(), "XX000");

    // Permissions: normal role denied, pg_stat_scan_tables allowed.
    s.simple_query("CREATE ROLE fsm_user; SET ROLE fsm_user;").expect("set role fsm_user");
    for q in [
        "SELECT pg_freespace('fsm_t'::regclass, 0)",
        "SELECT * FROM pg_freespace('fsm_t'::regclass)",
    ] {
        let err = s.simple_query(q).expect_err(q);
        assert_eq!(err.sqlstate.code(), "42501");
    }
    s.simple_query("RESET ROLE; SET ROLE pg_stat_scan_tables;").expect("set role pg_stat_scan_tables");
    assert_eq!(rows(&mut s, "SELECT pg_freespace('fsm_t'::regclass, 0) >= 0"), vec![vec![Datum::Bool(true)]]);
    assert!(!rows(&mut s, "SELECT * FROM pg_freespace('fsm_t'::regclass)").is_empty());
    s.simple_query("RESET ROLE; DROP ROLE fsm_user;").expect("cleanup role");

    // DROP + VERSION '1.2' + UPDATE TO '1.3' + DROP.
    s.simple_query("DROP EXTENSION pg_freespacemap;").expect("drop extension pg_freespacemap");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_extension WHERE extname = 'pg_freespacemap'"), vec![vec![Datum::Int8(0)]]);
    s.simple_query("CREATE EXTENSION pg_freespacemap VERSION '1.2';").expect("create 1.2");
    assert_eq!(
        rows(&mut s, "SELECT extversion FROM pg_extension WHERE extname = 'pg_freespacemap'"),
        vec![vec![Datum::text("1.2")]]
    );
    s.simple_query("ALTER EXTENSION pg_freespacemap UPDATE TO '1.3';").expect("update to 1.3");
    assert_eq!(
        rows(&mut s, "SELECT extversion FROM pg_extension WHERE extname = 'pg_freespacemap'"),
        vec![vec![Datum::text("1.3")]]
    );
    s.simple_query("DROP EXTENSION pg_freespacemap;").expect("drop extension pg_freespacemap again");
}

#[test]
fn pg_visibility_extension_end_to_end_parity() {
    let (_db, mut s) = open_main();
    s.simple_query("CREATE EXTENSION pg_visibility;").expect("create extension pg_visibility");

    // Extension metadata (\dx) matches PG 18.7.
    assert_eq!(
        rows(
            &mut s,
            "SELECT e.extname, e.extversion, a.comment \
               FROM pg_extension e \
               JOIN pg_available_extensions a ON a.name = e.extname \
              WHERE e.extname = 'pg_visibility'"
        ),
        vec![vec![
            Datum::text("pg_visibility"),
            Datum::text("1.2"),
            Datum::text("examine the visibility map (VM) and page-level visibility info"),
        ]]
    );

    s.simple_query(
        "CREATE TABLE vis_empty (id int); \
         CREATE TABLE vis_t (id int PRIMARY KEY, v text); \
         INSERT INTO vis_t SELECT g, repeat('z', 80) FROM generate_series(1, 300) g; \
         CREATE MATERIALIZED VIEW vis_mv AS SELECT id, v FROM vis_t; \
         CREATE VIEW vis_v AS SELECT 1 AS x; \
         CREATE SEQUENCE vis_seq; \
         CREATE TABLE vis_part (id int) PARTITION BY RANGE (id); \
         CREATE INDEX vis_part_idx ON vis_part (id);",
    )
    .expect("create pg_visibility test objects");

    let vis_pages = rows(&mut s, "SELECT pg_relation_size('vis_t'::regclass) / current_setting('block_size')::bigint")[0][0]
        .as_i64()
        .expect("vis_t page count");
    assert!(vis_pages >= 4, "expected >= 4 pages, got {vis_pages}");

    // Set known relpages/relallvisible/relallfrozen via pg_restore_relation_stats and verify truthfulness.
    s.simple_query(&format!(
        "SELECT pg_restore_relation_stats(\
             'schemaname', 'public', 'relname', 'vis_t', \
             'relpages', {vis_pages}, 'reltuples', 300.0::real, \
             'relallvisible', 3, 'relallfrozen', 1);",
    ))
    .expect("restore stats on vis_t");

    assert_eq!(
        rows(&mut s, "SELECT all_visible, all_frozen FROM pg_visibility_map_summary('vis_t'::regclass)"),
        vec![vec![Datum::Int8(3), Datum::Int8(1)]]
    );
    let expected_vm: Vec<Vec<Datum>> = (0..vis_pages)
        .map(|b| vec![Datum::Int8(b), Datum::Bool(b < 3), Datum::Bool(b < 1)])
        .collect();
    assert_eq!(
        rows(&mut s, "SELECT blkno, all_visible, all_frozen FROM pg_visibility_map('vis_t'::regclass) ORDER BY blkno"),
        expected_vm
    );
    let expected_vis: Vec<Vec<Datum>> = (0..vis_pages)
        .map(|b| vec![Datum::Int8(b), Datum::Bool(b < 3), Datum::Bool(b < 1), Datum::Bool(b < 3)])
        .collect();
    assert_eq!(
        rows(&mut s, "SELECT blkno, all_visible, all_frozen, pd_all_visible FROM pg_visibility('vis_t'::regclass) ORDER BY blkno"),
        expected_vis
    );
    assert_eq!(
        rows(&mut s, "SELECT all_visible, all_frozen FROM pg_visibility_map('vis_t'::regclass, 0)"),
        vec![vec![Datum::Bool(true), Datum::Bool(true)]]
    );
    assert_eq!(
        rows(&mut s, "SELECT all_visible, all_frozen, pd_all_visible FROM pg_visibility('vis_t'::regclass, 2)"),
        vec![vec![Datum::Bool(true), Datum::Bool(false), Datum::Bool(true)]]
    );
    // Past EOF returns false/false(/false).
    assert_eq!(
        rows(&mut s, "SELECT all_visible, all_frozen, pd_all_visible FROM pg_visibility('vis_t'::regclass, 99999)"),
        vec![vec![Datum::Bool(false), Datum::Bool(false), Datum::Bool(false)]]
    );
    assert!(rows(&mut s, "SELECT * FROM pg_visibility_map('vis_empty'::regclass)").is_empty());
    assert!(rows(&mut s, "SELECT * FROM pg_check_frozen('vis_t'::regclass)").is_empty());
    assert!(rows(&mut s, "SELECT * FROM pg_check_visible('vis_t'::regclass)").is_empty());
    assert!(rows(&mut s, "SELECT * FROM pg_visibility_map_summary('vis_mv'::regclass)").len() == 1);

    // pg_truncate_visibility_map zeroes all_visible and all_frozen.
    s.simple_query("SELECT pg_truncate_visibility_map('vis_t'::regclass)").expect("truncate vm");
    assert_eq!(
        rows(&mut s, "SELECT all_visible, all_frozen FROM pg_visibility_map_summary('vis_t'::regclass)"),
        vec![vec![Datum::Int8(0), Datum::Int8(0)]]
    );

    // Invalid block numbers -> 22023.
    for q in [
        "SELECT * FROM pg_visibility_map('vis_t'::regclass, -1)",
        "SELECT * FROM pg_visibility_map('vis_t'::regclass, 4294967295)",
        "SELECT * FROM pg_visibility('vis_t'::regclass, -1)",
        "SELECT * FROM pg_visibility('vis_t'::regclass, 4294967295)",
    ] {
        let err = s.simple_query(q).expect_err(q);
        assert_eq!(err.sqlstate.code(), "22023");
        assert_eq!(err.message, "invalid block number");
    }

    // Wrong relation kinds -> 42809 with exact PG detail.
    for (q, detail) in [
        ("SELECT * FROM pg_visibility('vis_part'::regclass, 0)", "This operation is not supported for partitioned tables."),
        ("SELECT * FROM pg_visibility_map('vis_t_pkey'::regclass)", "This operation is not supported for indexes."),
        ("SELECT * FROM pg_visibility_map_summary('vis_v'::regclass)", "This operation is not supported for views."),
        ("SELECT * FROM pg_check_frozen('vis_seq'::regclass)", "This operation is not supported for sequences."),
        ("SELECT * FROM pg_check_visible('vis_part_idx'::regclass)", "This operation is not supported for partitioned indexes."),
        ("SELECT pg_truncate_visibility_map('vis_v'::regclass)", "This operation is not supported for views."),
    ] {
        let err = s.simple_query(q).expect_err(q);
        assert_eq!(err.sqlstate.code(), "42809", "expected 42809 for {q}, got {err:?}");
        assert!(err.message.contains("is of wrong relation kind"), "got: {}", err.message);
        assert_eq!(err.detail.as_deref(), Some(detail));
    }

    // Missing relation OID -> XX000.
    let err = s.simple_query("SELECT * FROM pg_visibility_map(999999::oid::regclass)").expect_err("missing oid");
    assert_eq!(err.sqlstate.code(), "XX000");

    // Permissions: normal role denied on all 8; pg_stat_scan_tables allowed on 7 read functions, denied on truncate.
    s.simple_query("CREATE ROLE vis_user; SET ROLE vis_user;").expect("set role vis_user");
    for q in [
        "SELECT * FROM pg_visibility_map('vis_t'::regclass, 0)",
        "SELECT * FROM pg_visibility('vis_t'::regclass, 0)",
        "SELECT * FROM pg_visibility_map('vis_t'::regclass)",
        "SELECT * FROM pg_visibility('vis_t'::regclass)",
        "SELECT * FROM pg_visibility_map_summary('vis_t'::regclass)",
        "SELECT * FROM pg_check_frozen('vis_t'::regclass)",
        "SELECT * FROM pg_check_visible('vis_t'::regclass)",
        "SELECT pg_truncate_visibility_map('vis_t'::regclass)",
    ] {
        let err = s.simple_query(q).expect_err(q);
        assert_eq!(err.sqlstate.code(), "42501", "expected 42501 for {q}, got {err:?}");
    }
    s.simple_query("RESET ROLE; SET ROLE pg_stat_scan_tables;").expect("set role pg_stat_scan_tables");
    assert_eq!(rows(&mut s, "SELECT all_visible FROM pg_visibility_map_summary('vis_t'::regclass)"), vec![vec![Datum::Int8(0)]]);
    assert!(rows(&mut s, "SELECT * FROM pg_check_frozen('vis_t'::regclass)").is_empty());
    let err = s.simple_query("SELECT pg_truncate_visibility_map('vis_t'::regclass)").expect_err("truncate denied");
    assert_eq!(err.sqlstate.code(), "42501");
    s.simple_query("RESET ROLE; DROP ROLE vis_user;").expect("cleanup role");

    // DROP EXTENSION cleans up cleanly.
    s.simple_query("DROP EXTENSION pg_visibility;").expect("drop extension pg_visibility");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_extension WHERE extname = 'pg_visibility'"), vec![vec![Datum::Int8(0)]]);
}
