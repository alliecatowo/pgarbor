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

    // Verify all 45 bundled extensions are registered.
    assert_eq!(
        rows(&mut plain, "SELECT count(*) FROM pg_available_extensions"),
        vec![vec![Datum::Int8(45)]]
    );

    plain.simple_query("DROP EXTENSION sslinfo;").expect("drop extension sslinfo");
    assert_eq!(rows(&mut plain, "SELECT count(*) FROM pg_extension WHERE extname = 'sslinfo'"), vec![vec![Datum::Int8(0)]]);
    plain.close();
}
