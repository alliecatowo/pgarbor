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
