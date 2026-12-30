use crate::support::{open_main, rows};
use pgarbor_types::Datum;

#[test]
fn pg_surgery_extension_end_to_end_parity() {
    let (_db, mut s) = open_main();
    s.simple_query("CREATE EXTENSION pg_surgery;").expect("create extension pg_surgery");

    assert_eq!(
        rows(
            &mut s,
            "SELECT e.extname, e.extversion, a.comment \
               FROM pg_extension e \
               JOIN pg_available_extensions a ON a.name = e.extname \
              WHERE e.extname = 'pg_surgery'"
        ),
        vec![vec![
            Datum::text("pg_surgery"),
            Datum::text("1.0"),
            Datum::text("extension to perform surgery on a damaged relation"),
        ]]
    );

    assert_eq!(
        rows(
            &mut s,
            "SELECT p.proname, l.lanname, p.prosrc, p.probin, pg_get_function_result(p.oid), \
                    p.provolatile::text, p.proisstrict, p.proparallel::text \
               FROM pg_proc p \
               JOIN pg_language l ON l.oid = p.prolang \
               JOIN pg_depend d ON d.objid = p.oid AND d.deptype = 'e' \
               JOIN pg_extension e ON e.oid = d.refobjid \
              WHERE e.extname = 'pg_surgery' \
              ORDER BY p.proname"
        ),
        vec![
            vec![
                Datum::text("heap_force_freeze"),
                Datum::text("c"),
                Datum::text("heap_force_freeze"),
                Datum::text("$libdir/pg_surgery"),
                Datum::text("void"),
                Datum::text("v"),
                Datum::Bool(true),
                Datum::text("u"),
            ],
            vec![
                Datum::text("heap_force_kill"),
                Datum::text("c"),
                Datum::text("heap_force_kill"),
                Datum::text("$libdir/pg_surgery"),
                Datum::text("void"),
                Datum::text("v"),
                Datum::Bool(true),
                Datum::text("u"),
            ],
        ]
    );

    s.simple_query(
        "CREATE TABLE surg_t (a int PRIMARY KEY); \
         INSERT INTO surg_t VALUES (100), (200), (300), (400), (500); \
         CREATE MATERIALIZED VIEW surg_mv AS SELECT g AS a FROM generate_series(1, 3) g; \
         CREATE VIEW surg_v AS SELECT 1 AS x; \
         CREATE SEQUENCE surg_seq; \
         CREATE TABLE surg_part (id int) PARTITION BY RANGE (id); \
         CREATE INDEX surg_part_idx ON surg_part (id);",
    )
    .expect("create pg_surgery test objects");

    // Empty tid[] is a no-op with no notices.
    let out = s
        .simple_query("SELECT heap_force_freeze('surg_t'::regclass, ARRAY[]::tid[]);")
        .expect("empty freeze");
    assert!(out[0].notices.is_empty());
    assert!(rows(&mut s, "SELECT a FROM surg_t WHERE xmin = 2").is_empty());

    // Freeze (0,4): sets xmin=2, xmax=0 without shifting ctid.
    s.simple_query("SELECT heap_force_freeze('surg_t'::regclass, ARRAY['(0,4)']::tid[]);")
        .expect("freeze (0,4)");
    assert_eq!(
        rows(&mut s, "SELECT ctid::text, xmax::text, a FROM surg_t WHERE xmin = 2"),
        vec![vec![Datum::text("(0,4)"), Datum::text("0"), Datum::Int4(400)]]
    );

    // Kill (0,4): gone from both seq scan and primary key index lookup.
    s.simple_query("SELECT heap_force_kill('surg_t'::regclass, ARRAY['(0,4)']::tid[]);")
        .expect("kill (0,4)");
    assert!(rows(&mut s, "SELECT a FROM surg_t WHERE ctid = '(0,4)'").is_empty());
    assert!(rows(&mut s, "SELECT a FROM surg_t WHERE a = 400").is_empty());

    // Subsequent kill/freeze on now-unused slot emits NOTICE.
    let out = s
        .simple_query("SELECT heap_force_kill('surg_t'::regclass, ARRAY['(0,4)']::tid[]);")
        .expect("kill unused (0,4)");
    assert_eq!(
        out[0].notices.iter().map(|n| n.message.as_str()).collect::<Vec<_>>(),
        vec!["skipping tid (0, 4) for relation \"surg_t\" because it is marked unused"]
    );

    // Freeze two TIDs while skipping out-of-range block.
    let out = s
        .simple_query("SELECT heap_force_freeze('surg_t'::regclass, ARRAY['(0,1)', '(0,3)', '(1,1)']::tid[]);")
        .expect("freeze with out-of-range block");
    assert_eq!(
        out[0].notices.iter().map(|n| n.message.as_str()).collect::<Vec<_>>(),
        vec!["skipping block 1 for relation \"surg_t\" because the block number is out of range"]
    );
    assert_eq!(
        rows(&mut s, "SELECT ctid::text, a FROM surg_t WHERE xmin = 2 ORDER BY a"),
        vec![
            vec![Datum::text("(0,1)"), Datum::Int4(100)],
            vec![Datum::text("(0,3)"), Datum::Int4(300)],
        ]
    );

    // Out-of-range item numbers.
    let out = s
        .simple_query("SELECT heap_force_freeze('surg_t'::regclass, ARRAY['(0,0)', '(0,6)']::tid[]);")
        .expect("out-of-range items");
    assert_eq!(
        out[0].notices.iter().map(|n| n.message.as_str()).collect::<Vec<_>>(),
        vec![
            "skipping tid (0, 0) for relation \"surg_t\" because the item number is out of range",
            "skipping tid (0, 6) for relation \"surg_t\" because the item number is out of range",
        ]
    );

    // Array validation errors.
    let err = s
        .simple_query("SELECT heap_force_kill('surg_t'::regclass, ARRAY[['(0,1)']]::tid[])")
        .expect_err("multidim tid[]");
    assert_eq!(err.sqlstate.code(), "22000");
    assert_eq!(err.message, "argument must be empty or one-dimensional array");
    let err = s
        .simple_query("SELECT heap_force_kill('surg_t'::regclass, ARRAY[NULL]::tid[])")
        .expect_err("null element in tid[]");
    assert_eq!(err.sqlstate.code(), "22004");
    assert_eq!(err.message, "array must not contain nulls");

    // Materialized view works.
    s.simple_query("SELECT heap_force_freeze('surg_mv'::regclass, ARRAY['(0,3)']::tid[]);")
        .expect("freeze mv");
    assert_eq!(rows(&mut s, "SELECT a FROM surg_mv WHERE xmin = 2"), vec![vec![Datum::Int4(3)]]);
    s.simple_query("SELECT heap_force_kill('surg_mv'::regclass, ARRAY['(0,3)']::tid[]);")
        .expect("kill mv");
    assert!(rows(&mut s, "SELECT a FROM surg_mv WHERE ctid = '(0,3)'").is_empty());

    // Unsupported relkinds.
    for (q, detail) in [
        ("SELECT heap_force_kill('surg_part'::regclass, ARRAY['(0,1)']::tid[])", "This operation is not supported for partitioned tables."),
        ("SELECT heap_force_kill('surg_t_pkey'::regclass, ARRAY['(0,1)']::tid[])", "This operation is not supported for indexes."),
        ("SELECT heap_force_kill('surg_v'::regclass, ARRAY['(0,1)']::tid[])", "This operation is not supported for views."),
        ("SELECT heap_force_freeze('surg_seq'::regclass, ARRAY['(0,1)']::tid[])", "This operation is not supported for sequences."),
        ("SELECT heap_force_freeze('surg_part_idx'::regclass, ARRAY['(0,1)']::tid[])", "This operation is not supported for partitioned indexes."),
    ] {
        let err = s.simple_query(q).expect_err(q);
        assert_eq!(err.sqlstate.code(), "42809", "expected 42809 for {q}, got {err:?}");
        assert!(err.message.contains("cannot operate on relation"), "got: {}", err.message);
        assert_eq!(err.detail.as_deref(), Some(detail));
    }

    // Missing relation OID.
    let err = s
        .simple_query("SELECT heap_force_kill(999999::oid::regclass, ARRAY[]::tid[])")
        .expect_err("missing oid");
    assert_eq!(err.sqlstate.code(), "XX000");

    // Large duplicate tid[] finishes cleanly.
    s.simple_query(
        "CREATE TABLE surg_dup (a int); INSERT INTO surg_dup VALUES (1); \
         SELECT heap_force_kill('surg_dup'::regclass, array(select '(0,1)'::tid from generate_series(1, 2000)));",
    )
    .expect("large duplicate tid[]");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM surg_dup"), vec![vec![Datum::Int8(0)]]);

    // Privileges: revoked from PUBLIC; explicit grant to non-owner still fails owner check.
    s.simple_query("CREATE ROLE surg_user; SET ROLE surg_user;").expect("set role");
    for q in [
        "SELECT heap_force_kill('surg_t'::regclass, ARRAY[]::tid[])",
        "SELECT heap_force_freeze('surg_t'::regclass, ARRAY[]::tid[])",
    ] {
        let err = s.simple_query(q).expect_err(q);
        assert_eq!(err.sqlstate.code(), "42501");
    }
    s.simple_query(
        "RESET ROLE; \
         GRANT EXECUTE ON FUNCTION heap_force_kill(regclass, tid[]) TO surg_user; \
         SET ROLE surg_user;",
    )
    .expect("grant execute to non-owner");
    let err = s
        .simple_query("SELECT heap_force_kill('surg_t'::regclass, ARRAY[]::tid[])")
        .expect_err("non-owner check");
    assert_eq!(err.sqlstate.code(), "42501");
    assert_eq!(err.message, "must be owner of table surg_t");
    s.simple_query("RESET ROLE; REVOKE EXECUTE ON FUNCTION heap_force_kill(regclass, tid[]) FROM surg_user; DROP ROLE surg_user;").expect("cleanup role");

    s.simple_query("DROP EXTENSION pg_surgery;").expect("drop extension pg_surgery");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_extension WHERE extname = 'pg_surgery'"), vec![vec![Datum::Int8(0)]]);
}

#[test]
fn pageinspect_extension_end_to_end_parity() {
    let (_db, mut s) = open_main();
    s.simple_query("CREATE EXTENSION pageinspect;").expect("create extension pageinspect");

    assert_eq!(
        rows(
            &mut s,
            "SELECT e.extname, e.extversion, a.comment \
               FROM pg_extension e \
               JOIN pg_available_extensions a ON a.name = e.extname \
              WHERE e.extname = 'pageinspect'"
        ),
        vec![vec![
            Datum::text("pageinspect"),
            Datum::text("1.12"),
            Datum::text("inspect the contents of database pages at a low level"),
        ]]
    );

    assert_eq!(
        rows(
            &mut s,
            "SELECT count(*) \
               FROM pg_proc p \
               JOIN pg_depend d ON d.objid = p.oid AND d.deptype = 'e' \
               JOIN pg_extension e ON e.oid = d.refobjid \
              WHERE e.extname = 'pageinspect'"
        ),
        vec![vec![Datum::Int8(11)]]
    );

    s.simple_query(
        "CREATE TABLE pi_t (id int PRIMARY KEY, v text); \
         INSERT INTO pi_t SELECT g, 'row' || g FROM generate_series(1, 20) g; \
         CREATE INDEX pi_hash_idx ON pi_t USING hash (id); \
         CREATE INDEX pi_brin_idx ON pi_t USING brin (id); \
         CREATE TABLE pi_geo (p point); \
         INSERT INTO pi_geo VALUES ('(1,2)'); \
         CREATE INDEX pi_gist_idx ON pi_geo USING gist (p); \
         CREATE VIEW pi_v AS SELECT 1 AS x; \
         CREATE TABLE pi_part (id int) PARTITION BY RANGE (id); \
         CREATE SEQUENCE pi_seq;",
    )
    .expect("create pageinspect test objects");

    // Raw page size + page_header round-trip.
    assert_eq!(
        rows(&mut s, "SELECT octet_length(get_raw_page('pi_t', 0)), octet_length(get_raw_page('pi_t', 'main', 0))"),
        vec![vec![Datum::Int4(8192), Datum::Int4(8192)]]
    );
    assert_eq!(
        rows(&mut s, "SELECT pagesize, version, special FROM page_header(get_raw_page('pi_t', 0))"),
        vec![vec![Datum::Int4(8192), Datum::Int2(4), Datum::Int4(8192)]]
    );

    // heap_page_items decodes synthesized heap page.
    let items = rows(&mut s, "SELECT lp, lp_flags, t_ctid::text, octet_length(t_data) > 0 FROM heap_page_items(get_raw_page('pi_t', 0)) ORDER BY lp");
    assert_eq!(items.len(), 20);
    assert_eq!(items[0], vec![Datum::Int2(1), Datum::Int2(1), Datum::text("(0,1)"), Datum::Bool(true)]);
    assert_eq!(items[19], vec![Datum::Int2(20), Datum::Int2(1), Datum::text("(0,20)"), Datum::Bool(true)]);

    // Arbitrary / short bytea never panics.
    let err = s.simple_query("SELECT * FROM page_header('\\x0102'::bytea)").expect_err("short page_header");
    assert_eq!(err.sqlstate.code(), "22023");
    assert_eq!(err.detail.as_deref(), Some("Expected 8192 bytes, got 2."));
    let err = s.simple_query("SELECT * FROM heap_page_items('\\x0102'::bytea)").expect_err("short heap_page_items");
    assert_eq!(err.sqlstate.code(), "22023");
    assert_eq!(err.message, "input page too small (2 bytes)");

    // B-tree functions.
    let meta = rows(&mut s, "SELECT magic, version, root >= 1, allequalimage FROM bt_metap('pi_t_pkey')");
    assert_eq!(meta, vec![vec![Datum::Int4(0x053162), Datum::Int4(4), Datum::Bool(true), Datum::Bool(true)]]);
    let stats = rows(&mut s, "SELECT blkno, type::text, page_size, live_items FROM bt_page_stats('pi_t_pkey', 1)");
    assert_eq!(stats, vec![vec![Datum::Int8(1), Datum::text("l"), Datum::Int4(8192), Datum::Int4(20)]]);
    let bt_items = rows(&mut s, "SELECT itemoffset, ctid::text, dead FROM bt_page_items('pi_t_pkey', 1)");
    assert_eq!(bt_items.len(), 20);

    // B-tree error checks.
    let err = s.simple_query("SELECT * FROM bt_metap('pi_t')").expect_err("not btree");
    assert_eq!(err.sqlstate.code(), "42809");
    assert_eq!(err.message, "\"pi_t\" is not a btree index");
    let err = s.simple_query("SELECT * FROM bt_page_stats('pi_t_pkey', 0)").expect_err("meta page");
    assert_eq!(err.sqlstate.code(), "22023");
    assert_eq!(err.message, "block 0 is a meta page");
    let err = s.simple_query("SELECT * FROM bt_page_items('pi_t_pkey', 999)").expect_err("out of range");
    assert_eq!(err.sqlstate.code(), "22023");
    assert_eq!(err.message, "block number 999 is out of range");

    // BRIN, Hash, GiST, FSM decoders on synthesized pages.
    let brin = rows(&mut s, "SELECT magic, version, pagesperrange FROM brin_metapage_info(get_raw_page('pi_brin_idx', 0))");
    assert_eq!(brin, vec![vec![Datum::text("0xA8109CFA"), Datum::Int4(1), Datum::Int4(128)]]);
    let hash = rows(
        &mut s,
        "SELECT magic, version, array_length(spares, 1), array_length(mapp, 1) \
           FROM hash_metapage_info(get_raw_page('pi_hash_idx', 0))",
    );
    assert_eq!(hash, vec![vec![Datum::Int8(0x0644_0640), Datum::Int8(4), Datum::Int4(98), Datum::Int4(1024)]]);
    let gist = rows(&mut s, "SELECT flags FROM gist_page_opaque_info(get_raw_page('pi_gist_idx', 0))");
    assert_eq!(gist.len(), 1);
    assert!(matches!(&gist[0][0], Datum::Array(arr) if arr.items == vec![Datum::text("leaf")]));
    assert!(rows(&mut s, "SELECT fsm_page_contents(('\\x' || repeat('00', 8192))::bytea)") == vec![vec![Datum::Null]]);
    assert!(rows(&mut s, "SELECT brin_metapage_info(('\\x' || repeat('00', 8192))::bytea)") == vec![vec![Datum::Null]]);
    assert!(rows(&mut s, "SELECT gist_page_opaque_info(('\\x' || repeat('00', 8192))::bytea)") == vec![vec![Datum::Null]]);

    // Reject wrong page types cleanly.
    let err = s.simple_query("SELECT * FROM brin_metapage_info(get_raw_page('pi_t', 0))").expect_err("heap as brin");
    assert_eq!(err.sqlstate.code(), "22023");
    let err = s.simple_query("SELECT * FROM hash_metapage_info(get_raw_page('pi_t', 0))").expect_err("heap as hash");
    assert_eq!(err.sqlstate.code(), "22023");
    let err = s.simple_query("SELECT * FROM gist_page_opaque_info(get_raw_page('pi_t', 0))").expect_err("heap as gist");
    assert_eq!(err.sqlstate.code(), "22023");

    // Non-storage relkinds and bad block/fork args.
    let err = s.simple_query("SELECT get_raw_page('pi_v', 0)").expect_err("view");
    assert_eq!(err.sqlstate.code(), "42809");
    assert_eq!(err.detail.as_deref(), Some("This operation is not supported for views."));
    let err = s.simple_query("SELECT get_raw_page('pi_part', 0)").expect_err("partitioned table");
    assert_eq!(err.sqlstate.code(), "42809");
    assert_eq!(err.detail.as_deref(), Some("This operation is not supported for partitioned tables."));
    let err = s.simple_query("SELECT get_raw_page('pi_t', 'bogus', 0)").expect_err("bad fork");
    assert_eq!(err.sqlstate.code(), "22023");
    let err = s.simple_query("SELECT get_raw_page('pi_t', -1)").expect_err("negative blkno");
    assert_eq!(err.sqlstate.code(), "22023");
    let err = s.simple_query("SELECT get_raw_page('pi_t', 99)").expect_err("oob blkno");
    assert_eq!(err.sqlstate.code(), "22023");

    // Sequence page works.
    assert_eq!(rows(&mut s, "SELECT octet_length(get_raw_page('pi_seq', 0))"), vec![vec![Datum::Int4(8192)]]);

    // Superuser-only privileges.
    s.simple_query("CREATE ROLE pi_user; SET ROLE pi_user;").expect("set role");
    for q in [
        "SELECT get_raw_page('pi_t', 0)",
        "SELECT get_raw_page('pi_t', 'main', 0)",
        "SELECT * FROM page_header(('\\x' || repeat('00', 8192))::bytea)",
        "SELECT * FROM heap_page_items(('\\x' || repeat('00', 8192))::bytea)",
        "SELECT * FROM bt_metap('pi_t_pkey')",
        "SELECT * FROM bt_page_stats('pi_t_pkey', 1)",
        "SELECT * FROM bt_page_items('pi_t_pkey', 1)",
        "SELECT fsm_page_contents(('\\x' || repeat('00', 8192))::bytea)",
        "SELECT * FROM brin_metapage_info(('\\x' || repeat('00', 8192))::bytea)",
        "SELECT * FROM hash_metapage_info(('\\x' || repeat('00', 8192))::bytea)",
        "SELECT * FROM gist_page_opaque_info(('\\x' || repeat('00', 8192))::bytea)",
    ] {
        let err = s.simple_query(q).expect_err(q);
        assert_eq!(err.sqlstate.code(), "42501", "expected 42501 for {q}, got {err:?}");
    }
    s.simple_query("RESET ROLE; GRANT EXECUTE ON FUNCTION bt_metap(text) TO pi_user; SET ROLE pi_user;")
        .expect("grant bt_metap");
    let err = s.simple_query("SELECT * FROM bt_metap('pi_t_pkey')").expect_err("still requires superuser");
    assert_eq!(err.sqlstate.code(), "42501");
    assert_eq!(err.message, "must be superuser to use pageinspect functions");
    s.simple_query("RESET ROLE; REVOKE EXECUTE ON FUNCTION bt_metap(text) FROM pi_user; DROP ROLE pi_user;").expect("cleanup role");

    s.simple_query("DROP EXTENSION pageinspect;").expect("drop extension pageinspect");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_extension WHERE extname = 'pageinspect'"), vec![vec![Datum::Int8(0)]]);
}

#[test]
fn pg_walinspect_extension_end_to_end_parity() {
    let (_db, mut s) = open_main();
    s.simple_query("CREATE EXTENSION pg_walinspect;").expect("create extension pg_walinspect");

    assert_eq!(
        rows(
            &mut s,
            "SELECT e.extname, e.extversion, a.comment \
               FROM pg_extension e \
               JOIN pg_available_extensions a ON a.name = e.extname \
              WHERE e.extname = 'pg_walinspect'"
        ),
        vec![vec![
            Datum::text("pg_walinspect"),
            Datum::text("1.1"),
            Datum::text("functions to inspect contents of PostgreSQL Write-Ahead Log"),
        ]]
    );

    assert_eq!(
        rows(
            &mut s,
            "SELECT p.proname, p.proretset, p.probin \
               FROM pg_proc p \
               JOIN pg_depend d ON d.objid = p.oid AND d.deptype = 'e' \
               JOIN pg_extension e ON e.oid = d.refobjid \
              WHERE e.extname = 'pg_walinspect' \
              ORDER BY p.proname"
        ),
        vec![
            vec![Datum::text("pg_get_wal_block_info"), Datum::Bool(true), Datum::text("$libdir/pg_walinspect")],
            vec![Datum::text("pg_get_wal_record_info"), Datum::Bool(false), Datum::text("$libdir/pg_walinspect")],
            vec![Datum::text("pg_get_wal_records_info"), Datum::Bool(true), Datum::text("$libdir/pg_walinspect")],
            vec![Datum::text("pg_get_wal_records_info_till_end_of_wal"), Datum::Bool(true), Datum::text("$libdir/pg_walinspect")],
            vec![Datum::text("pg_get_wal_stats"), Datum::Bool(true), Datum::text("$libdir/pg_walinspect")],
            vec![Datum::text("pg_get_wal_stats_till_end_of_wal"), Datum::Bool(true), Datum::text("$libdir/pg_walinspect")],
        ]
    );

    // Valid LSN ranges return honest empty sets.
    assert!(rows(&mut s, "SELECT * FROM pg_get_wal_records_info('0/1000', '0/2000')").is_empty());
    assert!(rows(&mut s, "SELECT * FROM pg_get_wal_records_info_till_end_of_wal('0/1000')").is_empty());
    assert!(rows(&mut s, "SELECT * FROM pg_get_wal_stats('0/1000', '0/2000')").is_empty());
    assert!(rows(&mut s, "SELECT * FROM pg_get_wal_stats('0/1000', '0/2000', true)").is_empty());
    assert!(rows(&mut s, "SELECT * FROM pg_get_wal_stats_till_end_of_wal('0/1000')").is_empty());
    assert!(rows(&mut s, "SELECT * FROM pg_get_wal_block_info('0/1000', '0/2000')").is_empty());
    assert!(rows(&mut s, "SELECT * FROM pg_get_wal_block_info('0/1000', '0/2000', false)").is_empty());

    // start_lsn > end_lsn rejected with PG exact error.
    for q in [
        "SELECT * FROM pg_get_wal_records_info('0/2000', '0/1000')",
        "SELECT * FROM pg_get_wal_stats('0/2000', '0/1000', false)",
        "SELECT * FROM pg_get_wal_block_info('0/2000', '0/1000', true)",
    ] {
        let err = s.simple_query(q).expect_err(q);
        assert_eq!(err.sqlstate.code(), "22023", "expected 22023 for {q}, got {err:?}");
        assert_eq!(err.message, "WAL start LSN must be less than end LSN");
    }

    // pg_get_wal_record_info rejects unreadable LSN.
    let err = s.simple_query("SELECT * FROM pg_get_wal_record_info('0/0')").expect_err("lsn 0/0");
    assert_eq!(err.sqlstate.code(), "22023");

    // Privileges: denied to plain role, allowed to pg_read_server_files.
    s.simple_query("CREATE ROLE wi_user; SET ROLE wi_user;").expect("set role");
    for q in [
        "SELECT * FROM pg_get_wal_record_info('0/1000')",
        "SELECT * FROM pg_get_wal_records_info('0/1000', '0/2000')",
        "SELECT * FROM pg_get_wal_records_info_till_end_of_wal('0/1000')",
        "SELECT * FROM pg_get_wal_stats('0/1000', '0/2000', false)",
        "SELECT * FROM pg_get_wal_stats_till_end_of_wal('0/1000', false)",
        "SELECT * FROM pg_get_wal_block_info('0/1000', '0/2000', true)",
    ] {
        let err = s.simple_query(q).expect_err(q);
        assert_eq!(err.sqlstate.code(), "42501", "expected 42501 for {q}, got {err:?}");
    }
    s.simple_query("RESET ROLE; GRANT pg_read_server_files TO wi_user; SET ROLE wi_user;")
        .expect("grant pg_read_server_files");
    assert!(rows(&mut s, "SELECT * FROM pg_get_wal_records_info('0/1000', '0/2000')").is_empty());
    assert!(rows(&mut s, "SELECT * FROM pg_get_wal_block_info('0/1000', '0/2000', true)").is_empty());
    s.simple_query("RESET ROLE; DROP ROLE wi_user;").expect("cleanup role");

    s.simple_query("DROP EXTENSION pg_walinspect;").expect("drop extension pg_walinspect");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_extension WHERE extname = 'pg_walinspect'"), vec![vec![Datum::Int8(0)]]);
}

#[test]
fn pg_logicalinspect_extension_end_to_end_parity() {
    let (_db, mut s) = open_main();
    s.simple_query("CREATE EXTENSION pg_logicalinspect;").expect("create extension pg_logicalinspect");

    assert_eq!(
        rows(
            &mut s,
            "SELECT e.extname, e.extversion, a.comment \
               FROM pg_extension e \
               JOIN pg_available_extensions a ON a.name = e.extname \
              WHERE e.extname = 'pg_logicalinspect'"
        ),
        vec![vec![
            Datum::text("pg_logicalinspect"),
            Datum::text("1.0"),
            Datum::text("functions to inspect logical decoding components"),
        ]]
    );

    assert_eq!(
        rows(
            &mut s,
            "SELECT p.proname, p.proretset, p.probin \
               FROM pg_proc p \
               JOIN pg_depend d ON d.objid = p.oid AND d.deptype = 'e' \
               JOIN pg_extension e ON e.oid = d.refobjid \
              WHERE e.extname = 'pg_logicalinspect' \
              ORDER BY p.proname"
        ),
        vec![
            vec![Datum::text("pg_get_logical_snapshot_info"), Datum::Bool(false), Datum::text("$libdir/pg_logicalinspect")],
            vec![Datum::text("pg_get_logical_snapshot_meta"), Datum::Bool(false), Datum::text("$libdir/pg_logicalinspect")],
        ]
    );

    // NULL input returns NULL (strict).
    assert_eq!(rows(&mut s, "SELECT pg_get_logical_snapshot_info(NULL)"), vec![vec![Datum::Null]]);
    assert_eq!(rows(&mut s, "SELECT pg_get_logical_snapshot_meta(NULL)"), vec![vec![Datum::Null]]);

    // Invalid filenames rejected with PG 18.7 exact error.
    for bad in [
        "0-40796E18.foo",
        "0--40796E18.snap",
        "-1--40796E18.snap",
        "0/40796E18.foo.snap",
        "0/40796E18.snap",
        "0-40796e18.snap",
        "00-40796E18.snap",
        "",
        "../snapshots",
        "../snapshots/0-40796E18.snap",
    ] {
        let err = s
            .simple_query(&format!("SELECT * FROM pg_get_logical_snapshot_info('{bad}')"))
            .expect_err(bad);
        assert_eq!(err.sqlstate.code(), "XX000", "info bad={bad}: {err:?}");
        assert_eq!(err.message, format!("invalid snapshot file name \"{bad}\""));

        let err = s
            .simple_query(&format!("SELECT * FROM pg_get_logical_snapshot_meta('{bad}')"))
            .expect_err(bad);
        assert_eq!(err.sqlstate.code(), "XX000", "meta bad={bad}: {err:?}");
        assert_eq!(err.message, format!("invalid snapshot file name \"{bad}\""));
    }

    // Valid snapshot name reports missing file cleanly (58P01).
    let err = s
        .simple_query("SELECT * FROM pg_get_logical_snapshot_meta('0-40796E18.snap')")
        .expect_err("missing snap meta");
    assert_eq!(err.sqlstate.code(), "58P01");
    assert_eq!(err.message, "could not open file \"pg_logical/snapshots/0-40796E18.snap\": No such file or directory");
    let err = s
        .simple_query("SELECT * FROM pg_get_logical_snapshot_info('0-40796E18.snap')")
        .expect_err("missing snap info");
    assert_eq!(err.sqlstate.code(), "58P01");
    assert_eq!(err.message, "could not open file \"pg_logical/snapshots/0-40796E18.snap\": No such file or directory");

    // Permissions: denied to plain role, granted to pg_read_server_files.
    s.simple_query("CREATE ROLE li_user;").expect("create role");
    assert_eq!(
        rows(
            &mut s,
            "SELECT has_function_privilege('li_user', 'pg_get_logical_snapshot_info(text)', 'EXECUTE'), \
                    has_function_privilege('li_user', 'pg_get_logical_snapshot_meta(text)', 'EXECUTE')"
        ),
        vec![vec![Datum::Bool(false), Datum::Bool(false)]]
    );
    s.simple_query("SET ROLE li_user;").expect("set role");
    for q in [
        "SELECT * FROM pg_get_logical_snapshot_info('0-40796E18.snap')",
        "SELECT * FROM pg_get_logical_snapshot_meta('0-40796E18.snap')",
    ] {
        let err = s.simple_query(q).expect_err(q);
        assert_eq!(err.sqlstate.code(), "42501");
    }
    s.simple_query("RESET ROLE; GRANT pg_read_server_files TO li_user;").expect("grant pg_read_server_files");
    assert_eq!(
        rows(
            &mut s,
            "SELECT has_function_privilege('li_user', 'pg_get_logical_snapshot_info(text)', 'EXECUTE'), \
                    has_function_privilege('li_user', 'pg_get_logical_snapshot_meta(text)', 'EXECUTE')"
        ),
        vec![vec![Datum::Bool(true), Datum::Bool(true)]]
    );
    s.simple_query("DROP ROLE li_user;").expect("cleanup role");

    s.simple_query("DROP EXTENSION pg_logicalinspect;").expect("drop extension pg_logicalinspect");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_extension WHERE extname = 'pg_logicalinspect'"), vec![vec![Datum::Int8(0)]]);
}
