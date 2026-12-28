//! Wave 23 parity tests:
//! - `BEGIN; SELECT now() = statement_timestamp(); COMMIT;` and separate statements vs PG 18.7
//! - `isn` extension end-to-end (formatting, check digits, is_valid, make_valid, isn_weak, casts, btree)
//! - `amcheck` extension end-to-end (bt_index_check, bt_index_parent_check, gin_index_check, verify_heapam)

use crate::support::{open_main, rows};
use pgarbor_types::Datum;

#[test]
fn begin_now_equals_statement_timestamp_matches_pg18() {
    let (_db, mut s) = open_main();

    // Single multi-statement message: BEGIN; SELECT now() = statement_timestamp(); COMMIT; -> true.
    let out = s
        .simple_query("BEGIN; SELECT now() = statement_timestamp(), now() = transaction_timestamp(); COMMIT;")
        .expect("single-string begin select commit");
    assert_eq!(out[1].result.rows(), &[vec![Datum::Bool(true), Datum::Bool(true)]]);

    // After pg_sleep inside the same message before BEGIN -> still true.
    let out = s
        .simple_query("SELECT pg_sleep(0.01); BEGIN; SELECT now() = statement_timestamp(); COMMIT;")
        .expect("sleep then begin in same message");
    assert_eq!(out[2].result.rows(), &[vec![Datum::Bool(true)]]);

    // After COMMIT inside the same message -> true.
    let out = s
        .simple_query("BEGIN; SELECT 1; COMMIT; SELECT now() = statement_timestamp();")
        .expect("commit then select in same message");
    assert_eq!(out[3].result.rows(), &[vec![Datum::Bool(true)]]);

    // After COMMIT AND CHAIN inside the same message -> true.
    let out = s
        .simple_query("BEGIN; SELECT pg_sleep(0.005); COMMIT AND CHAIN; SELECT now() = statement_timestamp(); COMMIT;")
        .expect("commit and chain in same message");
    assert_eq!(out[3].result.rows(), &[vec![Datum::Bool(true)]]);

    // Separate messages: BEGIN, then later SELECT now() = statement_timestamp() -> false (now() < statement_timestamp()).
    s.simple_query("BEGIN;").expect("separate begin");
    std::thread::sleep(std::time::Duration::from_millis(5));
    let out = s
        .simple_query("SELECT now() = statement_timestamp(), now() < statement_timestamp();")
        .expect("separate select after begin");
    assert_eq!(out[0].result.rows(), &[vec![Datum::Bool(false), Datum::Bool(true)]]);
    s.simple_query("COMMIT;").expect("separate commit");
}

#[test]
fn isn_extension_end_to_end_parity() {
    let (_db, mut s) = open_main();
    s.simple_query("CREATE EXTENSION isn;").expect("create extension isn");

    // All 8 types parse and format matching PG 18.7 (short vs EAN13 forms).
    let r = rows(
        &mut s,
        "SELECT '978-0-393-04002-9'::isbn13::text, \
                '0-901690-54-6'::isbn::text, \
                '979-0-2306-7118-7'::ismn13::text, \
                'M-2306-7118-7'::ismn::text, \
                '977-1436-452-00-8'::issn13::text, \
                '1436-4522'::issn::text, \
                '012345678905'::upc::text, \
                '978-0-393-04002-9'::ean13::text",
    );
    assert_eq!(
        r,
        vec![vec![
            Datum::text("978-0-393-04002-9"),
            Datum::text("0-901690-54-6"),
            Datum::text("979-0-2306-7118-7"),
            Datum::text("M-2306-7118-7"),
            Datum::text("977-1436-452-00-8"),
            Datum::text("1436-4522"),
            Datum::text("012345678905"),
            Datum::text("978-0-393-04002-9"),
        ]]
    );

    // Casts between short, 13-digit, and ean13.
    let r = rows(
        &mut s,
        "SELECT '978-0-393-04002-9'::isbn13::isbn::text, \
                '0-901690-54-6'::isbn::isbn13::text, \
                '0-901690-54-6'::isbn::ean13::text, \
                '978-0-393-04002-9'::ean13::isbn13::text",
    );
    assert_eq!(
        r,
        vec![vec![
            Datum::text("0-393-04002-X"),
            Datum::text("978-0-901690-54-8"),
            Datum::text("978-0-901690-54-8"),
            Datum::text("978-0-393-04002-9"),
        ]]
    );

    // Invalid check digit rejected by default.
    let err = s.simple_query("SELECT '0-901690-54-7'::isbn;").expect_err("bad check digit");
    assert_eq!(err.sqlstate.code(), "22P02");
    assert!(err.message.contains("invalid check digit for ISBN"), "got: {}", err.message);

    // Wildcard '?' computes the valid check digit; explicit '!' marks a value invalid,
    // inspectable via is_valid / make_valid.
    let r = rows(
        &mut s,
        "SELECT is_valid('978-0-393-04002-?'::isbn13), \
                '978-0-393-04002-?'::isbn13::text, \
                is_valid('978-0-393-04002-0!'::isbn13), \
                '978-0-393-04002-0!'::isbn13::text, \
                make_valid('978-0-393-04002-0!'::isbn13)::text, \
                is_valid(make_valid('978-0-393-04002-0!'::isbn13))",
    );
    assert_eq!(
        r,
        vec![vec![
            Datum::Bool(true),
            Datum::text("978-0-393-04002-9"),
            Datum::Bool(false),
            Datum::text("978-0-393-04002-9!"),
            Datum::text("978-0-393-04002-9"),
            Datum::Bool(true),
        ]]
    );

    // isn_weak(bool) session toggle.
    assert_eq!(rows(&mut s, "SELECT isn_weak();"), vec![vec![Datum::Bool(false)]]);
    assert_eq!(rows(&mut s, "SELECT isn_weak(true);"), vec![vec![Datum::Bool(true)]]);
    assert_eq!(rows(&mut s, "SELECT isn_weak();"), vec![vec![Datum::Bool(true)]]);
    let weak = rows(&mut s, "SELECT isbn_in('0-901690-54-7')::text, is_valid(isbn_in('0-901690-54-7')), make_valid(isbn_in('0-901690-54-7'))::text");
    assert_eq!(
        weak,
        vec![vec![
            Datum::text("0-901690-54-6!"),
            Datum::Bool(false),
            Datum::text("0-901690-54-6"),
        ]]
    );
    assert_eq!(rows(&mut s, "SELECT isn_weak(false);"), vec![vec![Datum::Bool(false)]]);

    // B-tree comparison operators, ORDER BY, and index usage.
    s.simple_query(
        "CREATE TABLE books (id int PRIMARY KEY, code isbn13 NOT NULL); \
         CREATE INDEX books_code_idx ON books (code); \
         INSERT INTO books VALUES (1, '978-0-393-04002-9'), (2, '978-0-901690-54-8'), (3, '978-0-14-312774-1');",
    )
    .expect("create books table with btree index");
    let ordered = rows(&mut s, "SELECT code::text FROM books ORDER BY code");
    assert_eq!(
        ordered,
        vec![
            vec![Datum::text("978-0-14-312774-1")],
            vec![Datum::text("978-0-393-04002-9")],
            vec![Datum::text("978-0-901690-54-8")],
        ]
    );
    let cmp = rows(
        &mut s,
        "SELECT '978-0-14-312774-1'::isbn13 < '978-0-393-04002-9'::isbn13, \
                '978-0-393-04002-9'::isbn13 = '0-393-04002-X'::isbn, \
                '978-0-901690-54-8'::isbn13 > '978-0-393-04002-9'::isbn13",
    );
    assert_eq!(cmp, vec![vec![Datum::Bool(true), Datum::Bool(true), Datum::Bool(true)]]);
}

#[test]
fn amcheck_extension_end_to_end_parity() {
    let (_db, mut s) = open_main();
    s.simple_query("CREATE EXTENSION amcheck;").expect("create extension amcheck");

    // Extension metadata matches PG 18.7.
    assert_eq!(
        rows(&mut s, "SELECT extname, extversion FROM pg_extension WHERE extname = 'amcheck'"),
        vec![vec![Datum::text("amcheck"), Datum::text("1.5")]]
    );

    s.simple_query(
        "CREATE TABLE am_t (id int PRIMARY KEY, v text, doc tsvector); \
         INSERT INTO am_t VALUES (1, 'alpha', to_tsvector('english', 'hello world')); \
         CREATE INDEX am_hash ON am_t USING hash (v); \
         CREATE INDEX am_gin ON am_t USING gin (doc); \
         CREATE INDEX am_brin ON am_t USING brin (id); \
         CREATE VIEW am_v AS SELECT 1; \
         CREATE MATERIALIZED VIEW am_mv AS SELECT 1 AS x; \
         CREATE SEQUENCE am_seq; \
         CREATE TABLE am_part (id int) PARTITION BY RANGE (id); \
         CREATE INDEX am_part_idx ON am_part (id);",
    )
    .expect("create amcheck test objects");

    // Valid btree index checks (all default/optional arg counts).
    for q in [
        "SELECT bt_index_check('am_t_pkey'::regclass)",
        "SELECT bt_index_check('am_t_pkey'::regclass, true)",
        "SELECT bt_index_check('am_t_pkey'::regclass, true, true)",
        "SELECT bt_index_parent_check('am_t_pkey'::regclass)",
        "SELECT bt_index_parent_check('am_t_pkey'::regclass, true)",
        "SELECT bt_index_parent_check('am_t_pkey'::regclass, true, true)",
        "SELECT bt_index_parent_check('am_t_pkey'::regclass, true, true, true)",
        "SELECT gin_index_check('am_gin'::regclass)",
    ] {
        let out = s.simple_query(q).unwrap_or_else(|e| panic!("{q} failed: {e:?}"));
        assert_eq!(out[0].result.rows(), &[vec![Datum::text("")]], "{q}");
    }
    for q in [
        "SELECT bt_index_check(NULL)",
        "SELECT bt_index_parent_check(NULL)",
    ] {
        let out = s.simple_query(q).unwrap_or_else(|e| panic!("{q} failed: {e:?}"));
        assert_eq!(out[0].result.rows(), &[vec![Datum::Null]], "{q}");
    }

    // Valid verify_heapam calls return 0 corruption rows.
    for q in [
        "SELECT * FROM verify_heapam('am_t'::regclass)",
        "SELECT * FROM verify_heapam('am_t'::regclass, true, true, 'all-visible')",
        "SELECT * FROM verify_heapam('am_t'::regclass, skip => 'all-frozen')",
        "SELECT * FROM verify_heapam('am_mv'::regclass)",
        "SELECT * FROM verify_heapam('am_seq'::regclass)",
    ] {
        let out = s.simple_query(q).unwrap_or_else(|e| panic!("{q} failed: {e:?}"));
        assert!(out[0].result.rows().is_empty(), "{q} returned rows: {:?}", out[0].result.rows());
    }

    // Refuse non-index targets with 42809.
    for (q, expected_msg) in [
        ("SELECT bt_index_check('am_t'::regclass)", "\"am_t\" is not an index"),
        ("SELECT bt_index_check('am_v'::regclass)", "\"am_v\" is not an index"),
        ("SELECT bt_index_check('am_part'::regclass)", "\"am_part\" is not an index"),
        ("SELECT bt_index_parent_check('am_t'::regclass)", "\"am_t\" is not an index"),
        ("SELECT gin_index_check('am_t'::regclass)", "\"am_t\" is not an index"),
    ] {
        let err = s.simple_query(q).expect_err(q);
        assert_eq!(err.sqlstate.code(), "42809", "{q}");
        assert_eq!(err.message, expected_msg, "{q}");
    }

    // Refuse non-btree / partitioned indexes with 0A000 and authentic DETAIL.
    for (q, detail) in [
        ("SELECT bt_index_check('am_hash'::regclass)", "Relation \"am_hash\" is a hash index."),
        ("SELECT bt_index_check('am_gin'::regclass)", "Relation \"am_gin\" is a gin index."),
        ("SELECT bt_index_check('am_brin'::regclass)", "Relation \"am_brin\" is a brin index."),
        ("SELECT bt_index_check('am_part_idx'::regclass)", "Relation \"am_part_idx\" is a btree index."),
        ("SELECT bt_index_parent_check('am_hash'::regclass)", "Relation \"am_hash\" is a hash index."),
    ] {
        let err = s.simple_query(q).expect_err(q);
        assert_eq!(err.sqlstate.code(), "0A000", "{q}");
        assert_eq!(err.message, "expected \"btree\" index as targets for verification", "{q}");
        assert_eq!(err.detail.as_deref(), Some(detail), "{q}");
    }

    // gin_index_check refuses btree index.
    let err = s.simple_query("SELECT gin_index_check('am_t_pkey'::regclass)").expect_err("gin on btree");
    assert_eq!(err.sqlstate.code(), "0A000");
    assert_eq!(err.message, "expected \"gin\" index as targets for verification");
    assert_eq!(err.detail.as_deref(), Some("Relation \"am_t_pkey\" is a btree index."));

    // verify_heapam refuses non-heap relation kinds with 42809.
    for (q, msg, detail) in [
        ("SELECT * FROM verify_heapam('am_t_pkey'::regclass)", "cannot check relation \"am_t_pkey\"", "This operation is not supported for indexes."),
        ("SELECT * FROM verify_heapam('am_v'::regclass)", "cannot check relation \"am_v\"", "This operation is not supported for views."),
        ("SELECT * FROM verify_heapam('am_part'::regclass)", "cannot check relation \"am_part\"", "This operation is not supported for partitioned tables."),
    ] {
        let err = s.simple_query(q).expect_err(q);
        assert_eq!(err.sqlstate.code(), "42809", "{q}");
        assert_eq!(err.message, msg, "{q}");
        assert_eq!(err.detail.as_deref(), Some(detail), "{q}");
    }

    // verify_heapam validates NULL relation and skip option with 22023.
    let err = s.simple_query("SELECT * FROM verify_heapam(NULL)").expect_err("null rel");
    assert_eq!(err.sqlstate.code(), "22023");
    assert_eq!(err.message, "relation cannot be null");

    let err = s.simple_query("SELECT * FROM verify_heapam('am_t'::regclass, skip => 'invalid')").expect_err("invalid skip");
    assert_eq!(err.sqlstate.code(), "22023");
    assert_eq!(err.message, "invalid skip option");
    assert_eq!(err.hint.as_deref(), Some("Valid skip options are \"all-visible\", \"all-frozen\", and \"none\"."));

    // verify_heapam validates startblock / endblock on populated table.
    let err = s.simple_query("SELECT * FROM verify_heapam('am_t'::regclass, startblock => -1)").expect_err("neg startblock");
    assert_eq!(err.sqlstate.code(), "22023");
    assert!(err.message.starts_with("starting block number must be between 0 and "), "got: {}", err.message);

    let err = s.simple_query("SELECT * FROM verify_heapam('am_t'::regclass, endblock => -1)").expect_err("neg endblock");
    assert_eq!(err.sqlstate.code(), "22023");
    assert!(err.message.starts_with("ending block number must be between 0 and "), "got: {}", err.message);

    // Missing OID fails cleanly with XX000.
    let err = s.simple_query("SELECT bt_index_check(999999::oid::regclass)").expect_err("missing oid");
    assert_eq!(err.sqlstate.code(), "XX000");
    assert_eq!(err.message, "could not open relation with OID 999999");

    let err = s.simple_query("SELECT * FROM verify_heapam(999999::oid::regclass)").expect_err("missing oid heap");
    assert_eq!(err.sqlstate.code(), "XX000");
    assert_eq!(err.message, "could not open relation with OID 999999");
}

#[test]
fn pgstattuple_extension_end_to_end_parity() {
    let (_db, mut s) = open_main();
    s.simple_query("CREATE EXTENSION pgstattuple;").expect("create extension pgstattuple");

    // Extension catalog metadata matches PG 18.7.
    assert_eq!(
        rows(
            &mut s,
            "SELECT e.extname, e.extversion, a.comment \
               FROM pg_extension e \
               JOIN pg_available_extensions a ON a.name = e.extname \
              WHERE e.extname = 'pgstattuple'"
        ),
        vec![vec![
            Datum::text("pgstattuple"),
            Datum::text("1.5"),
            Datum::text("show tuple-level statistics"),
        ]]
    );

    s.simple_query(
        "CREATE TABLE pst_empty (id int, body text); \
         CREATE TABLE pst_t (id int PRIMARY KEY, v text, doc tsvector); \
         INSERT INTO pst_t SELECT g, repeat('x', 40), to_tsvector('english', 'hello world ' || g) FROM generate_series(1, 200) g; \
         DELETE FROM pst_t WHERE id <= 25; \
         CREATE INDEX pst_hash ON pst_t USING hash (v); \
         CREATE INDEX pst_gin ON pst_t USING gin (doc); \
         CREATE INDEX pst_brin ON pst_t USING brin (id); \
         CREATE VIEW pst_v AS SELECT 1; \
         CREATE MATERIALIZED VIEW pst_mv AS SELECT id, v FROM pst_t; \
         CREATE SEQUENCE pst_seq; \
         CREATE TABLE pst_part (id int) PARTITION BY RANGE (id);",
    )
    .expect("create pgstattuple test objects");

    // Empty table reports 0 tuples and 0 table_len.
    assert_eq!(
        rows(&mut s, "SELECT table_len, tuple_count, dead_tuple_count FROM pgstattuple('pst_empty'::regclass)"),
        vec![vec![Datum::Int8(0), Datum::Int8(0), Datum::Int8(0)]]
    );

    // Populated table with dead tuples: regclass and text overloads agree.
    let by_oid = rows(
        &mut s,
        "SELECT table_len, tuple_count, tuple_len, tuple_percent, dead_tuple_count, dead_tuple_len, dead_tuple_percent, free_space, free_percent \
           FROM pgstattuple('pst_t'::regclass)",
    );
    let by_name = rows(
        &mut s,
        "SELECT table_len, tuple_count, tuple_len, tuple_percent, dead_tuple_count, dead_tuple_len, dead_tuple_percent, free_space, free_percent \
           FROM pgstattuple('pst_t')",
    );
    assert_eq!(by_oid, by_name);
    let r = &by_oid[0];
    let table_len = r[0].as_i64().expect("table_len");
    let tuple_count = r[1].as_i64().expect("tuple_count");
    let tuple_len = r[2].as_i64().expect("tuple_len");
    let dead_count = r[4].as_i64().expect("dead_tuple_count");
    let dead_len = r[5].as_i64().expect("dead_tuple_len");
    let free_space = r[7].as_i64().expect("free_space");
    assert!(table_len > 0 && table_len % 8192 == 0, "unexpected table_len={table_len}");
    assert_eq!(tuple_count, 175);
    assert!(tuple_len > 0);
    assert_eq!(dead_count, 25);
    assert!(dead_len > 0);
    assert!(free_space >= 0);
    assert!(tuple_len + dead_len + free_space <= table_len);

    // Sequence works and has 1 tuple on 1 page.
    assert_eq!(
        rows(&mut s, "SELECT table_len, tuple_count, dead_tuple_count FROM pgstattuple('pst_seq'::regclass)"),
        vec![vec![Datum::Int8(8192), Datum::Int8(1), Datum::Int8(0)]]
    );

    // pgstattuple on btree and hash indexes succeeds.
    let bt_tup = rows(&mut s, "SELECT table_len > 0, tuple_count >= 0 FROM pgstattuple('pst_t_pkey'::regclass)");
    assert_eq!(bt_tup, vec![vec![Datum::Bool(true), Datum::Bool(true)]]);
    let hash_tup = rows(&mut s, "SELECT table_len > 0, tuple_count >= 0 FROM pgstattuple('pst_hash'::regclass)");
    assert_eq!(hash_tup, vec![vec![Datum::Bool(true), Datum::Bool(true)]]);

    // pgstattuple_approx works on table and matview.
    let approx = rows(
        &mut s,
        "SELECT table_len, scanned_percent, approx_tuple_count, dead_tuple_count, approx_free_space >= 0 \
           FROM pgstattuple_approx('pst_t'::regclass)",
    );
    assert_eq!(approx[0][0].as_i64(), Some(table_len));
    assert_eq!(approx[0][2].as_i64(), Some(175));
    assert_eq!(approx[0][3].as_i64(), Some(25));
    assert_eq!(approx[0][4], Datum::Bool(true));
    let approx_mv = rows(&mut s, "SELECT table_len > 0, approx_tuple_count = 175 FROM pgstattuple_approx('pst_mv'::regclass)");
    assert_eq!(approx_mv, vec![vec![Datum::Bool(true), Datum::Bool(true)]]);

    // pgstatindex (regclass & text) returns PG 18.7 version 4 and self-consistent page counts.
    let idx_oid = rows(
        &mut s,
        "SELECT version, tree_level, index_size, root_block_no, internal_pages, leaf_pages, empty_pages, deleted_pages \
           FROM pgstatindex('pst_t_pkey'::regclass)",
    );
    let idx_txt = rows(
        &mut s,
        "SELECT version, tree_level, index_size, root_block_no, internal_pages, leaf_pages, empty_pages, deleted_pages \
           FROM pgstatindex('pst_t_pkey')",
    );
    assert_eq!(idx_oid, idx_txt);
    let ir = &idx_oid[0];
    assert_eq!(ir[0].as_i32(), Some(4));
    let index_size = ir[2].as_i64().expect("index_size");
    let internal = ir[4].as_i64().expect("internal_pages");
    let leaf = ir[5].as_i64().expect("leaf_pages");
    let empty = ir[6].as_i64().expect("empty_pages");
    let deleted = ir[7].as_i64().expect("deleted_pages");
    assert_eq!(index_size, (1 + internal + leaf + empty + deleted) * 8192);

    // pgstatginindex returns version 2.
    assert_eq!(
        rows(&mut s, "SELECT version, pending_pages, pending_tuples FROM pgstatginindex('pst_gin'::regclass)"),
        vec![vec![Datum::Int4(2), Datum::Int4(0), Datum::Int8(0)]]
    );

    // pgstathashindex returns version 4 and self-consistent counts.
    let h = rows(
        &mut s,
        "SELECT version, bucket_pages >= 0, overflow_pages, unused_pages, dead_items, free_percent >= 0.0 \
           FROM pgstathashindex('pst_hash'::regclass)",
    );
    assert_eq!(
        h,
        vec![vec![Datum::Int4(4), Datum::Bool(true), Datum::Int8(0), Datum::Int8(0), Datum::Int8(0), Datum::Bool(true)]]
    );

    // pg_relpages (regclass & text) matches pg_relation_size / 8192.
    let rp = rows(&mut s, "SELECT pg_relpages('pst_t'::regclass), pg_relpages('pst_t'), pg_relpages('pst_seq'::regclass)");
    assert_eq!(rp, vec![vec![Datum::Int8(table_len / 8192), Datum::Int8(table_len / 8192), Datum::Int8(1)]]);

    // Permissions: unprivileged role is denied until granted pg_stat_scan_tables.
    s.simple_query("CREATE ROLE pst_user LOGIN; SET ROLE pst_user;").expect("set role pst_user");
    let err = s.simple_query("SELECT * FROM pgstattuple('pst_t'::regclass)").expect_err("denied");
    assert_eq!(err.sqlstate.code(), "42501");
    let err = s.simple_query("SELECT pg_relpages('pst_t')").expect_err("denied relpages");
    assert_eq!(err.sqlstate.code(), "42501");
    s.simple_query("RESET ROLE; GRANT pg_stat_scan_tables TO pst_user; SET ROLE pst_user;").expect("grant role");
    assert_eq!(rows(&mut s, "SELECT pg_relpages('pst_seq'::regclass)"), vec![vec![Datum::Int8(1)]]);
    s.simple_query("RESET ROLE; DROP ROLE pst_user;").expect("cleanup role");

    // Error SQLSTATEs match PG 18.7.
    for q in [
        "SELECT * FROM pgstattuple('pst_v'::regclass)",
        "SELECT * FROM pgstattuple('pst_part'::regclass)",
        "SELECT * FROM pgstattuple('pst_gin'::regclass)",
        "SELECT * FROM pgstattuple('pst_brin'::regclass)",
        "SELECT * FROM pgstattuple_approx('pst_v'::regclass)",
        "SELECT * FROM pgstattuple_approx('pst_seq'::regclass)",
    ] {
        let err = s.simple_query(q).expect_err(q);
        assert_eq!(err.sqlstate.code(), "0A000", "{q}: got {err:?}");
    }
    for q in [
        "SELECT * FROM pgstatindex('pst_t'::regclass)",
        "SELECT * FROM pgstatindex('pst_hash'::regclass)",
        "SELECT * FROM pgstatginindex('pst_t_pkey'::regclass)",
        "SELECT * FROM pgstathashindex('pst_t_pkey'::regclass)",
        "SELECT pg_relpages('pst_v'::regclass)",
        "SELECT pg_relpages('pst_part'::regclass)",
    ] {
        let err = s.simple_query(q).expect_err(q);
        assert_eq!(err.sqlstate.code(), "42809", "{q}: got {err:?}");
    }
    let err = s.simple_query("SELECT * FROM pgstattuple('no_such_table')").expect_err("missing rel");
    assert_eq!(err.sqlstate.code(), "42P01");
    let err = s.simple_query("SELECT * FROM pgstattuple(999999::oid::regclass)").expect_err("missing oid");
    assert_eq!(err.sqlstate.code(), "XX000");

    s.simple_query("DROP EXTENSION pgstattuple;").expect("drop extension pgstattuple");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_extension WHERE extname = 'pgstattuple'"), vec![vec![Datum::Int8(0)]]);
}

#[test]
fn pgrowlocks_extension_end_to_end_parity() {
    let (_db, mut s) = open_main();
    s.simple_query("CREATE EXTENSION pgrowlocks;").expect("create extension pgrowlocks");

    assert_eq!(
        rows(
            &mut s,
            "SELECT e.extname, e.extversion, a.comment \
               FROM pg_extension e \
               JOIN pg_available_extensions a ON a.name = e.extname \
              WHERE e.extname = 'pgrowlocks'"
        ),
        vec![vec![
            Datum::text("pgrowlocks"),
            Datum::text("1.2"),
            Datum::text("show row-level locking information"),
        ]]
    );

    s.simple_query(
        "CREATE TABLE prl_t (id int PRIMARY KEY, v text); \
         INSERT INTO prl_t VALUES (1, 'a'), (2, 'b'); \
         CREATE VIEW prl_v AS SELECT 1; \
         CREATE TABLE prl_part (id int) PARTITION BY RANGE (id); \
         CREATE MATERIALIZED VIEW prl_mv AS SELECT id FROM prl_t;",
    )
    .expect("create pgrowlocks test objects");

    // Happy path: no contended tuple locks -> 0 rows with exact column names.
    let out = s.simple_query("SELECT * FROM pgrowlocks('prl_t')").expect("pgrowlocks happy path");
    assert!(out[0].result.rows().is_empty());
    let col_names: Vec<&str> = match &out[0].result {
        pgarbor::StatementResult::Rows { columns, .. } => columns.iter().map(|c| c.name.as_str()).collect(),
        other => panic!("expected Rows, got {other:?}"),
    };
    assert_eq!(col_names, vec!["locked_row", "locker", "multi", "xids", "modes", "pids"]);

    // Error SQLSTATEs match PG 18.7.
    let err = s.simple_query("SELECT * FROM pgrowlocks('prl_part')").expect_err("partitioned table");
    assert_eq!(err.sqlstate.code(), "42809");
    assert_eq!(err.message, "\"prl_part\" is a partitioned table");
    assert_eq!(err.detail.as_deref(), Some("Partitioned tables do not contain rows."));

    for (q, msg) in [
        ("SELECT * FROM pgrowlocks('prl_v')", "\"prl_v\" is not a table"),
        ("SELECT * FROM pgrowlocks('prl_t_pkey')", "\"prl_t_pkey\" is not a table"),
        ("SELECT * FROM pgrowlocks('prl_mv')", "\"prl_mv\" is not a table"),
    ] {
        let err = s.simple_query(q).expect_err(q);
        assert_eq!(err.sqlstate.code(), "42809", "{q}");
        assert_eq!(err.message, msg, "{q}");
    }

    let err = s.simple_query("SELECT * FROM pgrowlocks('no_such_table')").expect_err("missing table");
    assert_eq!(err.sqlstate.code(), "42P01");

    // Privilege enforcement: requires SELECT or pg_stat_scan_tables.
    s.simple_query("CREATE ROLE prl_user LOGIN; SET ROLE prl_user;").expect("set role prl_user");
    let err = s.simple_query("SELECT * FROM pgrowlocks('prl_t')").expect_err("no select");
    assert_eq!(err.sqlstate.code(), "42501");
    s.simple_query("RESET ROLE; GRANT SELECT ON prl_t TO prl_user; SET ROLE prl_user;").expect("grant select");
    let out = s.simple_query("SELECT * FROM pgrowlocks('prl_t')").expect("with select");
    assert!(out[0].result.rows().is_empty());
    s.simple_query("RESET ROLE; REVOKE SELECT ON prl_t FROM prl_user; GRANT pg_stat_scan_tables TO prl_user; SET ROLE prl_user;")
        .expect("grant pg_stat_scan_tables");
    let out = s.simple_query("SELECT * FROM pgrowlocks('prl_t')").expect("with pg_stat_scan_tables");
    assert!(out[0].result.rows().is_empty());
    s.simple_query("RESET ROLE; DROP ROLE prl_user;").expect("cleanup role");

    s.simple_query("DROP EXTENSION pgrowlocks;").expect("drop extension pgrowlocks");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_extension WHERE extname = 'pgrowlocks'"), vec![vec![Datum::Int8(0)]]);
}

#[test]
fn pg_prewarm_extension_end_to_end_parity() {
    let (_db, mut s) = open_main();
    s.simple_query("CREATE EXTENSION pg_prewarm;").expect("create extension pg_prewarm");

    assert_eq!(
        rows(
            &mut s,
            "SELECT e.extname, e.extversion, a.comment \
               FROM pg_extension e \
               JOIN pg_available_extensions a ON a.name = e.extname \
              WHERE e.extname = 'pg_prewarm'"
        ),
        vec![vec![
            Datum::text("pg_prewarm"),
            Datum::text("1.2"),
            Datum::text("prewarm relation data"),
        ]]
    );

    s.simple_query(
        "CREATE TABLE pw_empty (id int); \
         CREATE TABLE pw_t (id int PRIMARY KEY, v text); \
         INSERT INTO pw_t SELECT g, repeat('a', 120) FROM generate_series(1, 300) g; \
         CREATE VIEW pw_v AS SELECT 1; \
         CREATE MATERIALIZED VIEW pw_mv AS SELECT id, v FROM pw_t; \
         CREATE SEQUENCE pw_seq; \
         CREATE TABLE pw_part (id int) PARTITION BY RANGE (id);",
    )
    .expect("create pg_prewarm test objects");

    let expected_pages = rows(&mut s, "SELECT pg_relation_size('pw_t'::regclass) / 8192")[0][0].as_i64().expect("pages");
    assert!(expected_pages >= 2, "expected multiple pages, got {expected_pages}");

    // Default args and all 3 modes return the exact block count.
    for q in [
        "SELECT pg_prewarm('pw_t'::regclass)",
        "SELECT pg_prewarm('pw_t'::regclass, 'prefetch')",
        "SELECT pg_prewarm('pw_t'::regclass, 'read')",
        "SELECT pg_prewarm('pw_t'::regclass, 'buffer', 'main')",
    ] {
        assert_eq!(rows(&mut s, q), vec![vec![Datum::Int8(expected_pages)]], "{q}");
    }

    // Sub-range clamping and empty ranges.
    assert_eq!(rows(&mut s, "SELECT pg_prewarm('pw_t'::regclass, 'buffer', 'main', 0, 0)"), vec![vec![Datum::Int8(1)]]);
    assert_eq!(rows(&mut s, "SELECT pg_prewarm('pw_t'::regclass, 'buffer', 'main', 0, 1)"), vec![vec![Datum::Int8(2)]]);
    assert_eq!(rows(&mut s, "SELECT pg_prewarm('pw_t'::regclass, 'buffer', 'main', 1, 0)"), vec![vec![Datum::Int8(0)]]);
    assert_eq!(rows(&mut s, "SELECT pg_prewarm('pw_empty'::regclass)"), vec![vec![Datum::Int8(0)]]);
    assert_eq!(rows(&mut s, "SELECT pg_prewarm('pw_t'::regclass, 'read', 'fsm')"), vec![vec![Datum::Int8(0)]]);
    assert_eq!(rows(&mut s, "SELECT pg_prewarm('pw_t'::regclass, 'read', 'vm')"), vec![vec![Datum::Int8(0)]]);
    assert_eq!(rows(&mut s, "SELECT pg_prewarm('pw_seq'::regclass)"), vec![vec![Datum::Int8(1)]]);
    assert_eq!(rows(&mut s, "SELECT pg_prewarm('pw_mv'::regclass)")[0][0].as_i64(), Some(expected_pages));
    assert!(rows(&mut s, "SELECT pg_prewarm('pw_t_pkey'::regclass)")[0][0].as_i64().unwrap_or(0) >= 1);

    // Error SQLSTATEs match PG 18.7.
    for q in [
        "SELECT pg_prewarm(NULL)",
        "SELECT pg_prewarm('pw_t'::regclass, NULL)",
        "SELECT pg_prewarm('pw_t'::regclass, 'invalid')",
        "SELECT pg_prewarm('pw_t'::regclass, 'buffer', NULL)",
        "SELECT pg_prewarm('pw_t'::regclass, 'buffer', 'bogus')",
        "SELECT pg_prewarm('pw_t'::regclass, 'buffer', 'main', -1)",
        "SELECT pg_prewarm('pw_t'::regclass, 'buffer', 'main', 999999)",
        "SELECT pg_prewarm('pw_t'::regclass, 'buffer', 'main', 0, -1)",
        "SELECT pg_prewarm('pw_t'::regclass, 'buffer', 'main', 0, 999999)",
        "SELECT pg_prewarm('pw_empty'::regclass, 'buffer', 'main', 0, 0)",
    ] {
        let err = s.simple_query(q).expect_err(q);
        assert_eq!(err.sqlstate.code(), "22023", "{q}: got {err:?}");
    }

    for (q, detail) in [
        ("SELECT pg_prewarm('pw_part'::regclass)", "This operation is not supported for partitioned tables."),
        ("SELECT pg_prewarm('pw_v'::regclass)", "This operation is not supported for views."),
    ] {
        let err = s.simple_query(q).expect_err(q);
        assert_eq!(err.sqlstate.code(), "42809", "{q}");
        assert_eq!(err.detail.as_deref(), Some(detail), "{q}");
    }

    let err = s.simple_query("SELECT pg_prewarm(999999::oid::regclass)").expect_err("missing oid");
    assert_eq!(err.sqlstate.code(), "XX000");

    // Privilege enforcement.
    s.simple_query("CREATE ROLE pw_user LOGIN; SET ROLE pw_user;").expect("set role pw_user");
    let err = s.simple_query("SELECT pg_prewarm('pw_t'::regclass)").expect_err("denied");
    assert_eq!(err.sqlstate.code(), "42501");
    let err = s.simple_query("SELECT pg_prewarm('pw_t_pkey'::regclass)").expect_err("denied index");
    assert_eq!(err.sqlstate.code(), "42501");
    s.simple_query("RESET ROLE; DROP ROLE pw_user;").expect("cleanup role");

    // autoprewarm helpers.
    let err = s.simple_query("SELECT autoprewarm_start_worker()").expect_err("autoprewarm disabled");
    assert_eq!(err.sqlstate.code(), "55000");
    assert_eq!(err.message, "autoprewarm is disabled");
    let err = s.simple_query("SELECT autoprewarm_dump_now()").expect_err("autoprewarm dump unsupported");
    assert_eq!(err.sqlstate.code(), "0A000");

    s.simple_query("DROP EXTENSION pg_prewarm;").expect("drop extension pg_prewarm");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_extension WHERE extname = 'pg_prewarm'"), vec![vec![Datum::Int8(0)]]);
}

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
