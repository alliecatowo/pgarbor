//! Indexes on user operator classes: the comparison or hash function of the class decides what the
//! index finds, in which order, and what a unique index refuses.
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

use pgarbor::{Database, Session, SessionOptions, StatementResult};

fn session(db: &Database) -> Session {
    db.session("main", SessionOptions::default()).expect("session")
}

fn run(s: &mut Session, sql: &str) {
    s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {} {}", e.sqlstate.code(), e.message));
}

fn failure(s: &mut Session, sql: &str) -> (String, String) {
    let e = s.simple_query(sql).err().unwrap_or_else(|| panic!("{sql}: no error"));
    (e.sqlstate.code().to_string(), e.message.clone())
}

/// The single text column of a query, joined by spaces.
fn column(s: &mut Session, sql: &str) -> String {
    let out = s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {} {}", e.sqlstate.code(), e.message));
    match &out.last().expect("a statement").result {
        StatementResult::Rows { rows, .. } => {
            rows.iter().map(|r| r[0].as_str().unwrap_or("NULL").to_string()).collect::<Vec<_>>().join(" ")
        }
        other => panic!("expected rows: {other:?}"),
    }
}

/// `abs_ops` orders integers by their absolute value, which no key encoding knows.
const ABS_CLASS: &str = "
    CREATE FUNCTION abs_lt(int4, int4) RETURNS bool LANGUAGE plpgsql IMMUTABLE STRICT AS $$ BEGIN RETURN abs($1) < abs($2); END; $$;
    CREATE FUNCTION abs_eq(int4, int4) RETURNS bool LANGUAGE plpgsql IMMUTABLE STRICT AS $$ BEGIN RETURN abs($1) = abs($2); END; $$;
    CREATE FUNCTION abs_gt(int4, int4) RETURNS bool LANGUAGE plpgsql IMMUTABLE STRICT AS $$ BEGIN RETURN abs($1) > abs($2); END; $$;
    CREATE FUNCTION abs_cmp(int4, int4) RETURNS int4 LANGUAGE sql IMMUTABLE STRICT AS 'SELECT abs($1) - abs($2)';
    CREATE OPERATOR |<| (leftarg = int4, rightarg = int4, procedure = abs_lt, commutator = |>|);
    CREATE OPERATOR |=| (leftarg = int4, rightarg = int4, procedure = abs_eq, commutator = |=|);
    CREATE OPERATOR |>| (leftarg = int4, rightarg = int4, procedure = abs_gt, commutator = |<|);
    CREATE OPERATOR CLASS abs_ops FOR TYPE int4 USING btree AS
        OPERATOR 1 |<|, OPERATOR 3 |=|, OPERATOR 5 |>|, FUNCTION 1 abs_cmp(int4, int4);
    CREATE TABLE t (id int4, v int4);
    INSERT INTO t VALUES (1, 3), (2, -1), (3, 2), (4, -5), (5, NULL), (6, -3);";

#[test]
fn a_btree_searches_and_orders_with_the_comparison_function() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(&mut s, ABS_CLASS);
    run(&mut s, "CREATE INDEX t_abs ON t (v abs_ops); SET enable_seqscan = off; SET enable_bitmapscan = off");
    let plan = column(&mut s, "EXPLAIN (COSTS OFF) SELECT id FROM t WHERE v |>| 2");
    assert_eq!(plan, "Index Scan using t_abs on t   Index Cond: (v |>| 2)");
    assert_eq!(column(&mut s, "SELECT id::text FROM t WHERE v |>| 2"), "1 6 4");
    assert_eq!(column(&mut s, "SELECT id::text FROM t WHERE 3 |=| v ORDER BY id"), "1 6");
    // The operators of the builtin class are not members of this one.
    let plan = column(&mut s, "EXPLAIN (COSTS OFF) SELECT id FROM t WHERE v > 2");
    assert!(plan.starts_with("Seq Scan on t"), "{plan}");
    // Maintenance keeps the entry of the row, not of the key bytes.
    run(&mut s, "UPDATE t SET v = -9 WHERE id = 3; DELETE FROM t WHERE id = 1; INSERT INTO t VALUES (7, 4)");
    assert_eq!(column(&mut s, "SELECT id::text FROM t WHERE v |>| 2"), "6 7 4 3");
    // Sorting by the operator can take the order from the index.
    assert_eq!(column(&mut s, "SELECT v::text AS s FROM t ORDER BY v USING |<|"), "-1 -3 4 -5 -9 NULL");
    assert_eq!(column(&mut s, "SELECT v::text AS s FROM t WHERE v IS NOT NULL ORDER BY v USING |>| LIMIT 2"), "-9 -5");
}

#[test]
fn a_unique_index_refuses_keys_the_function_calls_equal() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(&mut s, ABS_CLASS);
    let (code, message) = failure(&mut s, "CREATE UNIQUE INDEX t_abs ON t (v abs_ops)");
    assert_eq!((code.as_str(), message.as_str()), ("23505", "could not create unique index \"t_abs\""));
    run(&mut s, "DELETE FROM t WHERE id = 6; CREATE UNIQUE INDEX t_abs ON t (v abs_ops)");
    let (code, message) = failure(&mut s, "INSERT INTO t VALUES (8, -2)");
    assert_eq!(code, "23505");
    assert_eq!(message, "duplicate key value violates unique constraint \"t_abs\"");
    let (code, _) = failure(&mut s, "UPDATE t SET v = 1 WHERE id = 3");
    assert_eq!(code, "23505");
    // The row's own key and a second NULL do not conflict.
    run(&mut s, "UPDATE t SET v = -2 WHERE id = 3; INSERT INTO t VALUES (9, NULL)");
    run(&mut s, "INSERT INTO t VALUES (10, -3) ON CONFLICT DO NOTHING");
    assert_eq!(column(&mut s, "SELECT count(*)::text FROM t"), "6");
}

/// The probe of such an index comes after that of an exclusion constraint, whose locks it must not wait
/// under. Results from PostgreSQL 18.6.
#[test]
fn on_conflict_arbitrates_beside_an_exclusion_constraint() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db);
    run(&mut s, ABS_CLASS);
    run(&mut s, "CREATE TABLE both_kinds (id int4, span int4range, EXCLUDE USING gist (span WITH &&));
        CREATE UNIQUE INDEX both_abs ON both_kinds (id abs_ops);
        INSERT INTO both_kinds VALUES (5, '[1,10)');
        INSERT INTO both_kinds VALUES (-5, '[20,30)') ON CONFLICT DO NOTHING;
        INSERT INTO both_kinds VALUES (6, '[5,6)') ON CONFLICT DO NOTHING;
        INSERT INTO both_kinds VALUES (-7, '[40,50)') ON CONFLICT DO NOTHING;
        INSERT INTO both_kinds VALUES (-5, '[60,70)') ON CONFLICT (id) DO UPDATE SET id = 8");
    let other = "INSERT INTO both_kinds VALUES (-8, '[70,80)') ON CONFLICT ON CONSTRAINT both_kinds_span_excl DO NOTHING";
    let (_, message) = failure(&mut s, other);
    assert_eq!(message, "duplicate key value violates unique constraint \"both_abs\"");
    assert_eq!(column(&mut s, "SELECT string_agg(id || ' ' || span, ', ' ORDER BY id) FROM both_kinds"), "-7 [40,50), 8 [1,10)");
}

#[test]
fn a_hash_class_hashes_with_its_function() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(&mut s, ABS_CLASS);
    run(
        &mut s,
        "CREATE FUNCTION abs_hash(int4) RETURNS int4 LANGUAGE sql IMMUTABLE STRICT AS 'SELECT abs($1) % 2';
         CREATE OPERATOR CLASS abs_hash_ops FOR TYPE int4 USING hash AS OPERATOR 1 |=|, FUNCTION 1 abs_hash(int4);
         CREATE INDEX t_hash ON t USING hash (v abs_hash_ops);
         SET enable_seqscan = off",
    );
    let plan = column(&mut s, "EXPLAIN (COSTS OFF) SELECT id FROM t WHERE v |=| 3");
    assert!(plan.contains("t_hash"), "{plan}");
    assert_eq!(column(&mut s, "SELECT id::text FROM t WHERE v |=| 3 ORDER BY id"), "1 6");
}

#[test]
fn a_user_access_method_works_as_its_handler() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(
        &mut s,
        "CREATE ACCESS METHOD tree2 TYPE INDEX HANDLER bthandler;
         CREATE TABLE t (id int4, v text);
         INSERT INTO t VALUES (1, 'b'), (2, 'a')",
    );
    let (code, message) = failure(&mut s, "CREATE INDEX t_id ON t USING tree2 (id)");
    assert_eq!(code, "42704");
    assert_eq!(message, "data type integer has no default operator class for access method \"tree2\"");
    run(
        &mut s,
        "CREATE OPERATOR CLASS int4_tree2 DEFAULT FOR TYPE int4 USING tree2 AS
             OPERATOR 1 <, OPERATOR 2 <=, OPERATOR 3 =, OPERATOR 4 >=, OPERATOR 5 >, FUNCTION 1 btint4cmp(int4, int4)",
    );
    run(&mut s, "CREATE UNIQUE INDEX t_id ON t USING tree2 (id); SET enable_seqscan = off");
    assert_eq!(
        column(&mut s, "SELECT pg_get_indexdef('t_id'::regclass)"),
        "CREATE UNIQUE INDEX t_id ON public.t USING tree2 (id)"
    );
    assert_eq!(column(&mut s, "SELECT v FROM t WHERE id = 2"), "a");
    let error = s.simple_query("DROP ACCESS METHOD tree2").err().expect("the index needs the class");
    assert_eq!(error.sqlstate.code(), "2BP01");
    assert_eq!(error.message, "cannot drop access method tree2 because other objects depend on it");
    assert_eq!(
        error.detail.as_deref(),
        Some("index t_id depends on operator class int4_tree2 for access method tree2")
    );
    run(&mut s, "DROP ACCESS METHOD tree2 CASCADE");
    assert_eq!(column(&mut s, "SELECT count(*)::text FROM pg_class WHERE relname = 't_id'"), "0");
}

#[test]
fn an_exclusion_constraint_depends_on_what_its_index_uses() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(
        &mut s,
        "CREATE ACCESS METHOD hash2 TYPE INDEX HANDLER hashhandler;
         CREATE OPERATOR CLASS int4_hash2 DEFAULT FOR TYPE int4 USING hash2 AS OPERATOR 1 =, FUNCTION 1 hashint4(int4);
         CREATE FUNCTION positive(int4) RETURNS bool LANGUAGE sql IMMUTABLE AS 'SELECT $1 > 0';
         CREATE TABLE ex (id int4, n int4, CONSTRAINT ex_id EXCLUDE USING hash2 (id WITH =) WHERE (positive(n)))",
    );
    let detail = |s: &mut Session, sql: &str| s.simple_query(sql).err().and_then(|e| e.detail.clone()).unwrap_or_default();
    assert_eq!(
        detail(&mut s, "DROP ACCESS METHOD hash2"),
        "constraint ex_id on table ex depends on operator class int4_hash2 for access method hash2"
    );
    assert_eq!(
        detail(&mut s, "DROP FUNCTION positive(int4)"),
        "constraint ex_id on table ex depends on function positive(integer)"
    );
    let left = "SELECT count(*)::text FROM pg_class c JOIN pg_index i ON i.indexrelid = c.oid WHERE c.relname = 'ex_id'";
    assert_eq!(detail(&mut s, "ALTER TABLE ex DROP COLUMN n"), "constraint ex_id on table ex depends on column n of table ex");
    run(&mut s, "BEGIN; ALTER TABLE ex DROP COLUMN n CASCADE");
    assert_eq!(column(&mut s, left), "0");
    run(&mut s, "ROLLBACK; DROP ACCESS METHOD hash2 CASCADE");
    assert_eq!(column(&mut s, left), "0");
    run(&mut s, "INSERT INTO ex VALUES (1, 1), (1, 1)");
}

#[test]
fn an_index_has_the_properties_of_the_handler_and_its_classes() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(
        &mut s,
        "CREATE ACCESS METHOD gist2 TYPE INDEX HANDLER gisthandler;
         CREATE TABLE t (id int4, p point, shape polygon);
         CREATE INDEX t_gist ON t USING gist (shape, p) INCLUDE (id);
         CREATE INDEX t_sp ON t USING spgist (shape) INCLUDE (id)",
    );
    let am = "SELECT string_agg(coalesce(pg_indexam_has_property(a.oid, p)::text, '-'), ' ')
              FROM pg_am a, unnest(ARRAY['can_order', 'can_unique', 'CAN_multi_col', 'can_exclude', 'can_include', 'index_scan']) p
              WHERE amname = 'gist2'";
    assert_eq!(column(&mut s, am), "false false true true true -");
    let columns = "SELECT string_agg(coalesce(pg_index_column_has_property(i::regclass, k, p)::text, '-'), ' ' ORDER BY i, k, p)
                   FROM unnest(ARRAY['t_gist', 't_sp']) i, generate_series(0, 3) k,
                        unnest(ARRAY['distance_orderable', 'returnable', 'search_nulls']) p";
    assert_eq!(column(&mut s, columns), "- - - true false true true true true - - - - - - true false true - true - - - -");
}

#[test]
fn only_a_default_btree_becomes_a_key() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(
        &mut s,
        "CREATE ACCESS METHOD tree2 TYPE INDEX HANDLER bthandler;
         CREATE OPERATOR CLASS int4_tree2 DEFAULT FOR TYPE int4 USING tree2 AS
             OPERATOR 1 <, OPERATOR 2 <=, OPERATOR 3 =, OPERATOR 4 >=, OPERATOR 5 >, FUNCTION 1 btint4cmp(int4, int4);
         CREATE TABLE t (id int4, v text, c varchar(9) COLLATE \"C\");
         CREATE UNIQUE INDEX other ON t USING tree2 (id);
         CREATE UNIQUE INDEX pattern ON t (v text_pattern_ops);
         CREATE UNIQUE INDEX collated ON t (v COLLATE \"C\");
         CREATE UNIQUE INDEX plain ON t (id, v, c)",
    );
    let refused = |s: &mut Session, index: &str| failure(s, &format!("ALTER TABLE t ADD UNIQUE USING INDEX {index}"));
    assert_eq!(refused(&mut s, "other"), ("42809".to_string(), "index \"other\" is not a btree".to_string()));
    for index in ["pattern", "collated"] {
        let message = format!("index \"{index}\" column number 1 does not have default sorting behavior");
        assert_eq!(refused(&mut s, index), ("42809".to_string(), message));
    }
    run(&mut s, "ALTER TABLE t ADD PRIMARY KEY USING INDEX plain");
}

#[test]
fn a_method_of_the_wrong_kind_is_refused() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(&mut s, "CREATE ACCESS METHOD heap2 TYPE TABLE HANDLER heap_tableam_handler");
    let class = "CREATE OPERATOR CLASS c FOR TYPE int4 USING heap2 AS OPERATOR 1 <";
    let expected = |name: &str, kind: &str| ("55000".to_string(), format!("access method \"{name}\" is not of type {kind}"));
    assert_eq!(failure(&mut s, class), expected("heap2", "INDEX"));
    assert_eq!(failure(&mut s, "SET default_table_access_method = btree"), expected("btree", "TABLE"));
    let missing = "invalid value for parameter \"default_table_access_method\": \"nope\"".to_string();
    for sql in ["SET default_table_access_method = nope", "SELECT set_config('default_table_access_method', 'nope', false)"] {
        assert_eq!(failure(&mut s, sql), ("22023".to_string(), missing.clone()));
    }
    run(&mut s, "SET default_table_access_method = heap2");
}

#[test]
fn a_built_in_key_beside_a_user_class_keeps_its_collation() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(&mut s, ABS_CLASS);
    run(&mut s, "CREATE TABLE u (v int4, s text); INSERT INTO u VALUES (1, 'b'), (1, 'A'), (1, 'a'), (1, 'B');
        CREATE INDEX u_i ON u (v abs_ops, s COLLATE \"en-US-x-icu\"); SET enable_seqscan = off; SET enable_bitmapscan = off");
    let plan = column(&mut s, "EXPLAIN (COSTS OFF) SELECT s FROM u WHERE v |=| 1");
    assert!(plan.starts_with("Index Scan using u_i on u"), "{plan}");
    assert_eq!(column(&mut s, "SELECT s FROM u WHERE v |=| 1"), "a A b B");
}

/// Run `insert` while another transaction holds the row it conflicts with, then let that transaction run
/// `meanwhile` and commit.
fn insert_against_a_locked_row(meanwhile: &str, insert: &'static str) -> String {
    let db = Arc::new(Database::in_memory().expect("database"));
    let mut a = session(&db);
    run(&mut a, ABS_CLASS);
    run(&mut a, "DELETE FROM t WHERE id = 6; CREATE UNIQUE INDEX t_abs ON t (v abs_ops); SET lock_timeout = '10s'");
    run(&mut a, "BEGIN; SELECT * FROM t WHERE id = 1 FOR UPDATE");
    let (done, finished) = mpsc::channel();
    let writer = db.clone();
    let b = thread::spawn(move || {
        let mut b = session(&writer);
        run(&mut b, "SET lock_timeout = '10s'");
        run(&mut b, insert);
        done.send(()).expect("receiver");
    });
    assert!(finished.recv_timeout(Duration::from_millis(500)).is_err(), "the insert must wait for the row");
    run(&mut a, meanwhile);
    run(&mut a, "COMMIT");
    b.join().expect("the waiting insert");
    column(&mut a, "SELECT id::text || ':' || v::text FROM t WHERE abs(v) IN (3, 100) ORDER BY id")
}

/// The wait for the conflicting row must not keep other writers out of the index. Results from
/// PostgreSQL 18.6.
#[test]
fn on_conflict_waits_for_the_row_without_the_index_lock() {
    let update = "INSERT INTO t VALUES (50, -3) ON CONFLICT (v) DO UPDATE SET id = t.id + 100";
    assert_eq!(insert_against_a_locked_row("INSERT INTO t VALUES (9, 100)", update), "9:100 101:3");
    assert_eq!(insert_against_a_locked_row("DELETE FROM t WHERE id = 1", update), "50:-3");
    // A new key frees the old one.
    assert_eq!(insert_against_a_locked_row("UPDATE t SET v = 100 WHERE id = 1", update), "1:100 50:-3");
    // DO NOTHING leaves the conflicting row unlocked, so it does not wait for the holder of its lock.
    let db = Database::in_memory().expect("database");
    let mut a = session(&db);
    run(&mut a, ABS_CLASS);
    run(&mut a, "DELETE FROM t WHERE id = 6; CREATE UNIQUE INDEX t_abs ON t (v abs_ops)");
    run(&mut a, "BEGIN; SELECT * FROM t WHERE id = 1 FOR UPDATE");
    thread::scope(|threads| {
        let skipped = threads.spawn(|| {
            let mut b = session(&db);
            run(&mut b, "SET lock_timeout = '1s'");
            run(&mut b, "INSERT INTO t VALUES (50, -3) ON CONFLICT DO NOTHING");
        });
        skipped.join().expect("the insert that skips");
    });
    run(&mut a, "COMMIT");
    assert_eq!(column(&mut a, "SELECT id::text FROM t WHERE abs(v) = 3"), "1");
}

/// An insert that waits for the writer removing a key of one unique index must not keep other writers
/// out of the compared indexes it found free before. Results from PostgreSQL 18.6.
#[test]
fn a_blocked_insert_waits_without_the_locks_of_earlier_indexes() {
    let db = Database::in_memory().expect("database");
    let mut a = session(&db);
    run(&mut a, ABS_CLASS);
    run(&mut a, "DROP TABLE t; CREATE TABLE t (a int, b int, c int, CONSTRAINT t_c EXCLUDE USING btree (c WITH =));
        CREATE UNIQUE INDEX t_a ON t (a abs_ops); CREATE UNIQUE INDEX t_b ON t (b abs_ops);
        INSERT INTO t VALUES (1, 1, 1); SET lock_timeout = '10s'");
    run(&mut a, "BEGIN; DELETE FROM t WHERE abs(b) = 1");
    let insert = "INSERT INTO t VALUES (5, -1, 5) ON CONFLICT ON CONSTRAINT t_c DO NOTHING";
    // A session stays on its thread, so the insert that waits has one of its own.
    thread::scope(|threads| {
        let waiting = threads.spawn(|| {
            let mut b = session(&db);
            run(&mut b, "SET lock_timeout = '10s'");
            run(&mut b, insert);
        });
        thread::sleep(Duration::from_millis(500));
        assert!(!waiting.is_finished(), "the insert must wait for the delete");
        run(&mut a, "INSERT INTO t VALUES (7, 9, 9)");
        run(&mut a, "COMMIT");
        waiting.join().expect("the waiting insert");
    });
    assert_eq!(column(&mut a, "SELECT a::text FROM t ORDER BY a"), "5 7");
}

/// citext has a key encoding of its own, which a class with another equality must not use.
#[test]
fn a_hash_class_on_an_extension_type_hashes_with_its_function() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(
        &mut s,
        "CREATE EXTENSION citext;
         CREATE FUNCTION ns_eq(citext, citext) RETURNS bool LANGUAGE plpgsql IMMUTABLE STRICT
           AS $$ BEGIN RETURN replace($1::text, ' ', '') = replace($2::text, ' ', ''); END $$;
         CREATE FUNCTION ns_hash(citext) RETURNS int4 LANGUAGE sql IMMUTABLE STRICT
           AS $$ SELECT hashtext(replace($1::text, ' ', '')) $$;
         CREATE OPERATOR === (leftarg = citext, rightarg = citext, procedure = ns_eq, commutator = ===);
         CREATE OPERATOR CLASS ns_ops FOR TYPE citext USING hash AS OPERATOR 1 ===, FUNCTION 1 ns_hash(citext);
         CREATE TABLE c (v citext);
         INSERT INTO c VALUES ('a b'), ('ab'), ('AB'), ('c');
         CREATE INDEX c_ns ON c USING hash (v ns_ops);
         CREATE INDEX c_default ON c USING hash (v);
         SET enable_seqscan = off",
    );
    // PostgreSQL 18.6: the class compares as text does, the default one of citext without case.
    assert_eq!(column(&mut s, "SELECT v::text FROM c WHERE v === 'ab' ORDER BY v::text COLLATE \"C\""), "a b ab");
    assert_eq!(column(&mut s, "SELECT v::text FROM c WHERE v = 'Ab' ORDER BY v::text COLLATE \"C\""), "AB ab");
}

/// PostgreSQL calls the comparison function with the collation of the index key, which the body of a
/// user-defined function cannot learn here: such an index is refused, not built in another order.
#[test]
fn a_comparison_function_of_the_user_is_refused_under_an_icu_collation() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(
        &mut s,
        "CREATE FUNCTION my_cmp(text, text) RETURNS int4 LANGUAGE sql IMMUTABLE STRICT
             AS 'SELECT CASE WHEN $1 < $2 THEN -1 WHEN $1 = $2 THEN 0 ELSE 1 END';
         CREATE OPERATOR CLASS my_text_ops FOR TYPE text USING btree AS OPERATOR 1 <, OPERATOR 2 <=, OPERATOR 3 =,
             OPERATOR 4 >=, OPERATOR 5 >, FUNCTION 1 my_cmp(text, text);
         CREATE TABLE t (s text);
         INSERT INTO t VALUES ('b'), ('a'), ('B')",
    );
    let (code, message) = failure(&mut s, "CREATE INDEX t_s ON t (s COLLATE \"en-x-icu\" my_text_ops)");
    assert_eq!(code, "0A000", "{message}");
    // The refused index leaves nothing behind, and code point order needs no collation.
    run(&mut s, "CREATE INDEX t_s ON t (s COLLATE \"C\" my_text_ops); SET enable_seqscan = off");
    assert_eq!(column(&mut s, "SELECT s FROM t ORDER BY s COLLATE \"C\""), "B a b");
}

/// A default class of an enum is not the builtin enum order under another name: the index is ordered by
/// its comparison function. Results from PostgreSQL 18.6.
#[test]
fn a_default_enum_class_orders_the_index_with_its_own_function() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(&mut s, "
        CREATE TYPE mood AS ENUM ('a', 'b', 'c');
        CREATE FUNCTION rcmp(mood, mood) RETURNS int4 LANGUAGE sql IMMUTABLE STRICT AS 'SELECT enum_cmp($2, $1)';
        CREATE FUNCTION rlt(mood, mood) RETURNS bool LANGUAGE sql IMMUTABLE STRICT AS 'SELECT enum_gt($1, $2)';
        CREATE FUNCTION req(mood, mood) RETURNS bool LANGUAGE sql IMMUTABLE STRICT AS 'SELECT enum_eq($1, $2)';
        CREATE FUNCTION rgt(mood, mood) RETURNS bool LANGUAGE sql IMMUTABLE STRICT AS 'SELECT enum_lt($1, $2)';
        CREATE OPERATOR <<< (leftarg = mood, rightarg = mood, procedure = rlt, commutator = >>>);
        CREATE OPERATOR === (leftarg = mood, rightarg = mood, procedure = req, commutator = ===);
        CREATE OPERATOR >>> (leftarg = mood, rightarg = mood, procedure = rgt, commutator = <<<);
        CREATE OPERATOR CLASS rmood DEFAULT FOR TYPE mood USING btree AS
            OPERATOR 1 <<<, OPERATOR 3 ===, OPERATOR 5 >>>, FUNCTION 1 rcmp(mood, mood);
        CREATE TABLE t (m mood);
        INSERT INTO t VALUES ('b'), ('c'), ('a');
        CREATE INDEX t_m ON t (m);
        SET enable_seqscan = off; SET enable_bitmapscan = off");
    assert_eq!(column(&mut s, "SELECT m::text AS s FROM t ORDER BY m USING <<<"), "c b a");
    assert_eq!(column(&mut s, "SELECT m::text FROM t WHERE m >>> 'c'"), "b a");
    // Range values compare in enum order, which this class does not have.
    assert_eq!(failure(&mut s, "CREATE TYPE mood_range AS RANGE (subtype = mood)").0, "0A000");
}

/// The bytes of two equal keys differ, so no key lock keeps a writer of the second apart from the
/// remover of the first: the check waits for the remover. Results from PostgreSQL 18.6.
#[test]
fn a_unique_check_waits_for_the_writer_that_removes_the_equal_key() {
    for (remove, end, taken) in [
        ("DELETE FROM t", "COMMIT", false),
        ("DELETE FROM t", "ROLLBACK", true),
        ("UPDATE t SET v = 7", "COMMIT", false),
    ] {
        for arbitrate in ["", " ON CONFLICT DO NOTHING"] {
            let db = Database::in_memory().expect("database");
            let mut a = session(&db);
            run(&mut a, ABS_CLASS);
            run(&mut a, "DELETE FROM t; INSERT INTO t VALUES (1, 1); CREATE UNIQUE INDEX t_abs ON t (v abs_ops)");
            run(&mut a, &format!("BEGIN; {remove}"));
            let mut b = session(&db);
            let insert = format!("INSERT INTO t VALUES (2, -1){arbitrate}");
            run(&mut b, "SET lock_timeout = '50ms'");
            assert_eq!(failure(&mut b, &insert).0, "55P03", "{remove} {arbitrate}");
            // A session stays on its thread, so the writer that is let wait has one of its own.
            let outcome = std::thread::scope(|threads| {
                let writer = threads.spawn(|| session(&db).simple_query(&insert).map(drop).map_err(|e| e.sqlstate.code().to_string()));
                std::thread::sleep(std::time::Duration::from_millis(100));
                run(&mut a, end);
                writer.join().expect("writer")
            });
            let expected = if taken && arbitrate.is_empty() { Err("23505".to_string()) } else { Ok(()) };
            assert_eq!(outcome, expected, "{remove} {end} {arbitrate}");
            let rows = column(&mut a, "SELECT id::text FROM t ORDER BY id");
            assert_eq!(rows.contains('2'), !taken, "{remove} {end} {arbitrate}: {rows}");
        }
    }
}

/// A write calls the comparison function on the new key. Results from PostgreSQL 18.6.
#[test]
fn a_write_fails_when_the_comparison_function_rejects_the_key() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db);
    run(&mut s, "CREATE FUNCTION num_lt(text, text) RETURNS bool LANGUAGE sql IMMUTABLE STRICT AS 'SELECT $1::int4 < $2::int4';
        CREATE FUNCTION num_cmp(text, text) RETURNS int4 LANGUAGE sql IMMUTABLE STRICT AS 'SELECT $1::int4 - $2::int4';
        CREATE OPERATOR |<| (leftarg = text, rightarg = text, procedure = num_lt);
        CREATE OPERATOR CLASS num_ops FOR TYPE text USING btree AS OPERATOR 1 |<|, FUNCTION 1 num_cmp(text, text);
        CREATE TABLE n (v text); CREATE INDEX ON n (v num_ops); INSERT INTO n VALUES (NULL), ('1')");
    for sql in ["INSERT INTO n VALUES ('x')", "UPDATE n SET v = 'x' WHERE v = '1'"] {
        assert_eq!(failure(&mut s, sql).0, "22P02", "{sql}");
    }
    assert_eq!(column(&mut s, "SELECT v FROM n"), "NULL 1");
}

/// A column that is a key twice is compared by the class of each key. Results from PostgreSQL 18.6.
#[test]
fn a_repeated_column_is_matched_by_the_class_of_each_key() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db);
    run(&mut s, "CREATE FUNCTION rev_cmp(int4, int4) RETURNS int4 LANGUAGE sql IMMUTABLE STRICT AS 'SELECT btint4cmp($2, $1)';
        CREATE OPERATOR CLASS rev_ops FOR TYPE int4 USING btree AS
            OPERATOR 1 >, OPERATOR 2 >=, OPERATOR 3 =, OPERATOR 4 <=, OPERATOR 5 <, FUNCTION 1 rev_cmp(int4, int4);
        CREATE TABLE r (a int4); INSERT INTO r VALUES (5), (10); CREATE INDEX ON r (a, a rev_ops);
        SET enable_seqscan = off; SET enable_bitmapscan = off");
    assert_eq!(column(&mut s, "SELECT a::text FROM r WHERE a = 5 AND a < 10"), "5");
    assert_eq!(column(&mut s, "SELECT a::text FROM r WHERE a = 10 AND a > 5"), "10");
}

/// A unique index keeps apart only the writers of equal keys: an insert that waits for the writer
/// removing an equal key keeps none of its writer's earlier keys from blocking anyone else. Results
/// from PostgreSQL 18.6.
#[test]
fn an_uncommitted_insert_holds_only_its_own_key() {
    let db = Database::in_memory().expect("database");
    let mut b = session(&db);
    run(&mut b, ABS_CLASS);
    run(&mut b, "DELETE FROM t; INSERT INTO t VALUES (1, 1); CREATE UNIQUE INDEX t_abs ON t (v abs_ops)");
    run(&mut b, "SET lock_timeout = '10s'; BEGIN; DELETE FROM t WHERE id = 1");
    let (inserted, first) = mpsc::channel();
    // A session stays on its thread, so the insert that waits has one of its own.
    thread::scope(|threads| {
        let waiting = threads.spawn(|| {
            let mut a = session(&db);
            run(&mut a, "SET lock_timeout = '10s'; BEGIN; INSERT INTO t VALUES (10, 10)");
            inserted.send(()).expect("receiver");
            run(&mut a, "INSERT INTO t VALUES (2, -1)");
            run(&mut a, "COMMIT");
        });
        first.recv_timeout(Duration::from_secs(5)).expect("the first insert");
        thread::sleep(Duration::from_millis(500));
        assert!(!waiting.is_finished(), "the insert must wait for the delete");
        let mut c = session(&db);
        run(&mut c, "SET lock_timeout = '50ms'");
        assert_eq!(failure(&mut c, "INSERT INTO t VALUES (3, -10)").0, "55P03");
        run(&mut b, "INSERT INTO t VALUES (20, 20)");
        run(&mut b, "COMMIT");
        waiting.join().expect("the waiting insert");
    });
    assert_eq!(column(&mut b, "SELECT v::text FROM t ORDER BY v"), "-1 10 20");
}

/// A key written but not committed keeps a writer of an equal one waiting, until the subtransaction
/// that wrote it is rolled back or the transaction ends. Results from PostgreSQL 18.6.
#[test]
fn a_writer_of_an_equal_key_waits_for_the_uncommitted_one() {
    let db = Database::in_memory().expect("database");
    let mut a = session(&db);
    run(&mut a, ABS_CLASS);
    run(&mut a, "DELETE FROM t; CREATE UNIQUE INDEX t_abs ON t (v abs_ops)");
    run(&mut a, "BEGIN; INSERT INTO t VALUES (1, 1); SAVEPOINT s; INSERT INTO t VALUES (2, 2)");
    let mut b = session(&db);
    run(&mut b, "SET lock_timeout = '50ms'");
    for arbitrate in ["", " ON CONFLICT DO NOTHING", " ON CONFLICT (v) DO UPDATE SET id = 9"] {
        for v in [-1, -2] {
            assert_eq!(failure(&mut b, &format!("INSERT INTO t VALUES (3, {v}){arbitrate}")).0, "55P03", "{v}{arbitrate}");
        }
    }
    run(&mut a, "ROLLBACK TO s");
    run(&mut b, "INSERT INTO t VALUES (4, -2)");
    assert_eq!(failure(&mut b, "INSERT INTO t VALUES (3, -1)").0, "55P03");
    run(&mut a, "COMMIT");
    assert_eq!(failure(&mut b, "INSERT INTO t VALUES (3, -1)").0, "23505");
    assert_eq!(column(&mut b, "SELECT id::text FROM t ORDER BY id"), "1 4");
}

/// A row that lost the conflicting key while the insert waited for it is not locked by that insert,
/// whose retry goes by the key alone. Results from PostgreSQL 18.6.
#[test]
fn a_retried_on_conflict_leaves_the_row_that_lost_the_key_unlocked() {
    for (meanwhile, rows) in [
        ("UPDATE t SET v = 100 WHERE id = 1", "1:100 2:-1 50:-3"),
        ("UPDATE t SET v = 100 WHERE id = 1; INSERT INTO t VALUES (7, 3)", "1:100 2:-1 107:3"),
    ] {
        let db = Database::in_memory().expect("database");
        let mut a = session(&db);
        run(&mut a, ABS_CLASS);
        run(&mut a, "DELETE FROM t WHERE id > 2; CREATE UNIQUE INDEX t_abs ON t (v abs_ops)");
        run(&mut a, "BEGIN; SELECT * FROM t WHERE id = 1 FOR UPDATE");
        let (inserted, retried) = mpsc::channel();
        let (looked, seen) = mpsc::channel();
        // A session stays on its thread, so the insert that waits has one of its own.
        thread::scope(|threads| {
            let db = &db;
            threads.spawn(move || {
                let mut b = session(db);
                run(&mut b, "SET lock_timeout = '10s'; BEGIN");
                run(&mut b, "INSERT INTO t VALUES (50, -3) ON CONFLICT (v) DO UPDATE SET id = t.id + 100");
                inserted.send(column(&mut b, "SELECT id::text || ':' || v::text FROM t ORDER BY id")).expect("receiver");
                seen.recv_timeout(Duration::from_secs(20)).expect("the look at the row");
                run(&mut b, "COMMIT");
            });
            assert!(retried.recv_timeout(Duration::from_millis(500)).is_err(), "the insert must wait for the row");
            run(&mut a, meanwhile);
            run(&mut a, "COMMIT");
            assert_eq!(retried.recv_timeout(Duration::from_secs(10)).expect("the insert"), rows, "{meanwhile}");
            assert_eq!(column(&mut a, "SELECT v::text FROM t WHERE id = 1 FOR UPDATE NOWAIT"), "100", "{meanwhile}");
            looked.send(()).expect("receiver");
        });
    }
}

/// An insert of one key does not keep out the update of another row to a free key, so the two
/// transactions may meet on that row without a deadlock. Results from PostgreSQL 18.6.
#[test]
fn an_uncommitted_insert_does_not_block_an_update_to_another_key() {
    let db = Database::in_memory().expect("database");
    let mut b = session(&db);
    run(&mut b, ABS_CLASS);
    run(&mut b, "DELETE FROM t; INSERT INTO t VALUES (1, 1), (2, 2); CREATE UNIQUE INDEX t_abs ON t (v abs_ops)");
    let (inserted, first) = mpsc::channel();
    let (updated, second) = mpsc::channel();
    // A session stays on its thread, so the update that waits has one of its own.
    thread::scope(|threads| {
        let db = &db;
        let waiting = threads.spawn(move || {
            let mut a = session(db);
            run(&mut a, "SET lock_timeout = '10s'; BEGIN; INSERT INTO t VALUES (3, 20)");
            inserted.send(()).expect("receiver");
            second.recv_timeout(Duration::from_secs(20)).expect("the update of the row");
            run(&mut a, "UPDATE t SET v = 40 WHERE id = 1");
            run(&mut a, "COMMIT");
        });
        first.recv_timeout(Duration::from_secs(5)).expect("the insert");
        run(&mut b, "SET lock_timeout = '50ms'; BEGIN; UPDATE t SET v = -30 WHERE id = 1");
        updated.send(()).expect("receiver");
        thread::sleep(Duration::from_millis(500));
        assert!(!waiting.is_finished(), "the second update must wait for the first");
        run(&mut b, "COMMIT");
        waiting.join().expect("the waiting update");
    });
    assert_eq!(column(&mut b, "SELECT id::text || ':' || v::text FROM t ORDER BY id"), "1:40 2:2 3:20");
}

/// Only the entries on the way to the new key's place are compared with it: for 100 after 1 to 32
/// those are 17, 25, 29, 31 and 32, whatever order the rows were stored in. Results from PostgreSQL 18.6.
#[test]
fn a_write_compares_the_new_key_only_along_its_search_path() {
    for values in ["generate_series(1, 32)", "(g * 13) % 32 + 1 FROM generate_series(0, 31) g"] {
        for (other, rejected) in [(2, false), (16, false), (17, true), (25, true), (30, false), (32, true)] {
            let db = Database::in_memory().expect("create");
            let mut s = session(&db);
            run(&mut s, &format!("CREATE FUNCTION c(int4, int4) RETURNS int4 LANGUAGE plpgsql IMMUTABLE STRICT AS $$
                BEGIN
                    IF ($1 = {other} AND $2 = 100) OR ($1 = 100 AND $2 = {other}) THEN RAISE 'compared'; END IF;
                    RETURN btint4cmp($1, $2);
                END $$;
                CREATE OPERATOR CLASS o FOR TYPE int4 USING btree AS OPERATOR 1 <, FUNCTION 1 c(int4, int4);
                CREATE TABLE t (v int4); CREATE INDEX ON t (v o); INSERT INTO t SELECT {values}"));
            if rejected {
                assert_eq!(failure(&mut s, "INSERT INTO t VALUES (100)").0, "P0001", "{other}");
            } else {
                run(&mut s, "INSERT INTO t VALUES (100)");
            }
        }
    }
}

/// A write calls the function a number of times that does not grow with the index. PostgreSQL 18.6 calls it
/// 13 times for this insert.
#[test]
fn a_write_to_a_large_compared_index_calls_the_function_a_bounded_number_of_times() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db);
    run(&mut s, "CREATE SEQUENCE calls;
        CREATE FUNCTION c(int4, int4) RETURNS int4 LANGUAGE plpgsql IMMUTABLE STRICT AS $$
            BEGIN PERFORM nextval('public.calls'); RETURN btint4cmp($1, $2); END $$;
        CREATE OPERATOR CLASS o FOR TYPE int4 USING btree AS OPERATOR 1 <, FUNCTION 1 c(int4, int4);
        CREATE TABLE t (v int4); INSERT INTO t SELECT (g * 7919) % 2000 FROM generate_series(1, 2000) g;
        CREATE INDEX ON t (v o); ALTER SEQUENCE calls RESTART");
    run(&mut s, "INSERT INTO t VALUES (1000)");
    let calls: i64 = column(&mut s, "SELECT last_value::text FROM calls").parse().expect("count");
    assert!((1..400).contains(&calls), "{calls}");
}

/// NULLs ahead of the other keys do not keep the function from seeing a new key. From PostgreSQL 18.6.
#[test]
fn a_key_is_compared_past_a_run_of_nulls() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db);
    run(&mut s, "CREATE FUNCTION c(int4, int4) RETURNS int4 LANGUAGE plpgsql IMMUTABLE STRICT AS $$
            BEGIN
                IF $1 = 100 OR $2 = 100 THEN RAISE 'compared'; END IF;
                RETURN btint4cmp($1, $2);
            END $$;
        CREATE OPERATOR CLASS o FOR TYPE int4 USING btree AS OPERATOR 1 <, FUNCTION 1 c(int4, int4);
        CREATE TABLE t (v int4); CREATE INDEX ON t (v o);
        INSERT INTO t SELECT NULL FROM generate_series(1, 300); INSERT INTO t VALUES (1)");
    assert_eq!(failure(&mut s, "INSERT INTO t VALUES (100)").0, "P0001");
}
