//! Attributes have versions and composite values say with which they were made. Every expected value is PostgreSQL
//! 18.7's, except where a test is about the file.
use crate::support;

use pgarbor::{Database, OpenOptions};
use support::{execute, seen, session};

const ALTERED: &str = "22P07 row type of datum tuple was altered after the datum's creation";

/// The versions of the attributes of a relation, numbered from the oldest.
const VERSIONS: &str = "CREATE FUNCTION v(t text) RETURNS text LANGUAGE sql AS $$ SELECT string_agg(x.n::text, ',' ORDER BY x.attnum) \
    FROM (SELECT attnum, dense_rank() OVER (ORDER BY (SELECT substr(o, 11)::numeric FROM unnest(attoptions) o WHERE o LIKE 'pg_attver=%')) n \
    FROM pg_attribute WHERE attrelid = t::regclass AND attnum > 0) x $$";

/// The highest version in the catalog.
const NEWEST: &str = "SELECT max(substr(o, 11)::bigint) FROM pg_attribute, unnest(attoptions) o WHERE o LIKE 'pg_attver=%'";

/// The bit of the superblock that keeps out builds that cannot read versioned values.
const COMPOSITE_VERSIONS: u64 = 1 << 37;

fn feature_flags(path: &std::path::Path) -> u64 {
    let bytes = std::fs::read(path).expect("read");
    let word = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().expect("word"));
    let seq = |slot: usize| word(slot + 48); // `commit_seq`
    word(if seq(4096) > seq(0) { 4096 } else { 0 } + 16)
}

#[test]
fn a_changed_type_renews_the_versions_from_that_attribute_on() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, VERSIONS);
    execute(&mut s, "CREATE TYPE a AS (x bytea, y bytea, z int)");
    assert_eq!(seen(&mut s, "SELECT v('a')"), "1,1,1");
    execute(&mut s, "ALTER TYPE a ADD ATTRIBUTE w int");
    assert_eq!(seen(&mut s, "SELECT v('a')"), "1,1,1,2");
    execute(&mut s, "ALTER TYPE a ALTER ATTRIBUTE y TYPE bytea");
    assert_eq!(seen(&mut s, "SELECT v('a')"), "1,2,2,2");
    execute(&mut s, "ALTER TYPE a DROP ATTRIBUTE x");
    execute(&mut s, "BEGIN; SAVEPOINT p; ALTER TYPE a ALTER ATTRIBUTE z TYPE text; ROLLBACK TO p; COMMIT");
    assert_eq!(seen(&mut s, "SELECT v('a')"), "1,2,2,2");
}

#[test]
fn a_new_definition_of_the_same_type_refuses_earlier_values_and_an_added_attribute_does_not() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE b AS (x bytea, y bytea)");
    let cursor = "BEGIN; DECLARE c CURSOR FOR SELECT r::text FROM (SELECT row('1', '2')::b AS r FROM generate_series(1, 3) OFFSET 0) s";
    execute(&mut s, cursor);
    assert_eq!(seen(&mut s, "FETCH c"), r#"("\\x31","\\x32")"#);
    execute(&mut s, "ALTER TYPE b ALTER ATTRIBUTE x TYPE bytea");
    assert_eq!(seen(&mut s, "FETCH c"), ALTERED);
    execute(&mut s, "ROLLBACK");
    execute(&mut s, cursor);
    execute(&mut s, "ALTER TYPE b ADD ATTRIBUTE z int");
    assert_eq!(seen(&mut s, "FETCH c"), r#"("\\x31","\\x32",)"#);
    execute(&mut s, "ROLLBACK");
    execute(&mut s, cursor);
    execute(&mut s, "ALTER TYPE b DROP ATTRIBUTE x");
    assert_eq!(seen(&mut s, "FETCH c"), r#"("\\x32")"#);
}

#[test]
fn an_attribute_dropped_and_added_again_is_null_in_stored_values() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE b AS (x bytea, y bytea); CREATE TABLE s (k b); INSERT INTO s VALUES ('(1,2)')");
    execute(&mut s, "ALTER TYPE b DROP ATTRIBUTE y; ALTER TYPE b ADD ATTRIBUTE y bytea");
    assert_eq!(seen(&mut s, "SELECT k::text, (k).y IS NULL FROM s"), r#"("\\x31",)|t"#);
}

#[test]
fn an_index_on_a_composite_type_follows_its_attributes() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE b AS (x int, y int); CREATE TABLE h (k int, v b); CREATE UNIQUE INDEX ON h (v)");
    execute(&mut s, "INSERT INTO h SELECT g, ROW(g, null)::b FROM generate_series(1, 3) g; ALTER TYPE b ADD ATTRIBUTE z text");
    let twice = "23505 duplicate key value violates unique constraint \"h_v_idx\"";
    assert_eq!(seen(&mut s, "INSERT INTO h VALUES (4, ROW(1, null, null))"), twice);
    execute(&mut s, "SET enable_seqscan = off; UPDATE h SET v = ROW(2, null, 'n') WHERE k = 2");
    assert_eq!(seen(&mut s, "SELECT k FROM h WHERE v = ROW(2, null, 'n')::b"), "2");
    execute(&mut s, "ALTER TYPE b DROP ATTRIBUTE y");
    assert_eq!(seen(&mut s, "SELECT k FROM h WHERE v = ROW(3, null)::b"), "3");
    assert_eq!(seen(&mut s, "INSERT INTO h VALUES (4, ROW(3, null))"), twice);
}

/// PostgreSQL does not check an index when a dropped attribute makes keys equal.
#[test]
fn keys_made_equal_by_a_dropped_attribute_stay_and_later_ones_are_refused() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE c AS (a int, b int); CREATE TABLE r (v c PRIMARY KEY, n int); CREATE TABLE l (v c[] UNIQUE)");
    execute(&mut s, "INSERT INTO r VALUES (ROW(1,1), 1), (ROW(1,2), 2), (ROW(1,3), 3)");
    execute(&mut s, "INSERT INTO l VALUES (ARRAY[ROW(1,1)::c]), (ARRAY[ROW(1,2)::c])");
    execute(&mut s, "ALTER TYPE c DROP ATTRIBUTE b");
    let taken = "23505 duplicate key value violates unique constraint \"r_pkey\"";
    let unbuilt = "23505 could not create unique index \"r_pkey\"";
    assert_eq!(seen(&mut s, "SELECT count(*) FROM r WHERE v = ROW(1)::c"), "3");
    assert_eq!(seen(&mut s, "REINDEX TABLE r"), unbuilt);
    // The row that was first under the key goes; the others still have it.
    execute(&mut s, "DELETE FROM r WHERE n = 1");
    assert_eq!(seen(&mut s, "INSERT INTO r VALUES (ROW(1), 9)"), taken);
    execute(&mut s, "INSERT INTO r VALUES (ROW(1), 9) ON CONFLICT DO NOTHING");
    execute(&mut s, "INSERT INTO r VALUES (ROW(1), 9) ON CONFLICT (v) DO UPDATE SET n = 77");
    execute(&mut s, "UPDATE r SET n = n + 100");
    assert_eq!(seen(&mut s, "SELECT string_agg(n::text, ',' ORDER BY n) FROM r"), "103,177");
    execute(&mut s, "DELETE FROM l WHERE ctid = (SELECT min(ctid) FROM l)");
    assert_eq!(seen(&mut s, "INSERT INTO l VALUES (ARRAY[ROW(1)::c])"), "23505 duplicate key value violates unique constraint \"l_v_key\"");
    // Writing the indexes again, as these do, does not check them either.
    execute(&mut s, "ALTER TYPE c ADD ATTRIBUTE z int; CLUSTER r USING r_pkey");
    execute(&mut s, "VACUUM FULL r");
    assert_eq!(seen(&mut s, "SELECT count(*) FROM r WHERE v = ROW(1, null)::c"), "2");
    execute(&mut s, "DELETE FROM r WHERE n = 103");
    assert_eq!(seen(&mut s, "INSERT INTO r VALUES (ROW(1, null), 9)"), taken);
    execute(&mut s, "DELETE FROM r");
    execute(&mut s, "INSERT INTO r VALUES (ROW(1, null), 9)");
    assert_eq!(seen(&mut s, "INSERT INTO r VALUES (ROW(1, null), 10)"), taken);
}

#[test]
fn an_index_on_an_expression_that_makes_a_composite_follows_its_attributes() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE e AS (a int); CREATE TABLE u (k int); INSERT INTO u VALUES (1), (7)");
    execute(&mut s, "CREATE UNIQUE INDEX uu ON u ((array[row(k)::e])); ALTER TYPE e ADD ATTRIBUTE y int");
    assert_eq!(seen(&mut s, "INSERT INTO u VALUES (7)"), "23505 duplicate key value violates unique constraint \"uu\"");
}

#[test]
fn a_row_made_by_an_earlier_plan_has_the_version_of_the_plan() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE t AS (a int, b bytea)");
    execute(&mut s, "CREATE FUNCTION f() RETURNS int LANGUAGE plpgsql AS $$ BEGIN ALTER TYPE t ALTER ATTRIBUTE b TYPE text; RETURN 1; END $$");
    assert_eq!(seen(&mut s, r"SELECT (ROW(f(), '\x4649584d45'::bytea)::t)::text"), ALTERED);
}

#[test]
fn a_record_that_took_a_row_shows_an_attribute_added_later() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE d AS (x int, y int, z int); ALTER TYPE d DROP ATTRIBUTE x");
    execute(&mut s, "CREATE FUNCTION f() RETURNS text LANGUAGE plpgsql AS $$ DECLARE r d; q record; BEGIN r := row(1,2); q := r; ALTER TYPE d ADD ATTRIBUTE w int; RETURN r::text || q::text; END $$");
    assert_eq!(seen(&mut s, "SELECT f()"), "(1,2,)(1,2,)");
}

#[test]
fn a_row_variable_is_not_copied_into_one_that_knows_another_definition() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE t AS (b text)");
    execute(&mut s, "CREATE FUNCTION f() RETURNS text LANGUAGE plpgsql AS $$ DECLARE r1 t; r2 t; BEGIN r2 := ROW('old')::t; ALTER TYPE t ALTER ATTRIBUTE b TYPE bytea; r1 := ROW('new')::t; r2 := r1; RETURN r2.b; END $$");
    assert_eq!(seen(&mut s, "SELECT f()"), "55000 assigned value is incompatible with the variable's type");
}

#[test]
fn a_string_literal_is_read_as_the_type_of_a_row_variable() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE t AS (a int, b text)");
    execute(&mut s, "CREATE FUNCTION f() RETURNS text LANGUAGE plpgsql AS $$ DECLARE r t; BEGIN r := '(1,x)'; RETURN r.b || r.a; END $$");
    assert_eq!(seen(&mut s, "SELECT f()"), "x1");
}

#[test]
fn a_function_result_and_a_trigger_row_with_a_dropped_attribute_are_whole_values() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE d AS (x int, y int, z int); ALTER TYPE d DROP ATTRIBUTE x; CREATE TABLE ds (k d)");
    execute(&mut s, "CREATE FUNCTION mk() RETURNS d LANGUAGE plpgsql AS $$ BEGIN RETURN row(1,2); END $$");
    execute(&mut s, "INSERT INTO ds SELECT mk(); INSERT INTO ds VALUES (mk())");
    assert_eq!(seen(&mut s, "SELECT string_agg(k::text, ' ') FROM ds"), "(1,2) (1,2)");
    execute(&mut s, "CREATE TABLE p (a int, b int, note text) PARTITION BY LIST (a)");
    execute(&mut s, "CREATE TABLE p1 (gone int, note text, b int, a int); ALTER TABLE p1 DROP COLUMN gone; ALTER TABLE p ATTACH PARTITION p1 FOR VALUES IN (1)");
    execute(&mut s, "CREATE FUNCTION shown(r p1) RETURNS text LANGUAGE sql AS $$ SELECT r::text $$");
    execute(&mut s, "CREATE FUNCTION tr() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.note := shown(NEW); RETURN NEW; END $$");
    execute(&mut s, "CREATE TRIGGER tr BEFORE INSERT ON p1 FOR EACH ROW EXECUTE FUNCTION tr()");
    assert_eq!(seen(&mut s, "INSERT INTO p VALUES (1, 2, 'n') RETURNING note"), "(n,2,1)");
}

#[test]
fn a_type_gains_an_attribute_while_its_values_are_updated() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE e AS (a int, b int); CREATE TABLE v (k int, x e); INSERT INTO v VALUES (1, '(1,2)')");
    execute(&mut s, "CREATE FUNCTION addit() RETURNS int LANGUAGE plpgsql AS $$ BEGIN ALTER TYPE e ADD ATTRIBUTE c int; RETURN 5; END $$");
    execute(&mut s, "UPDATE v SET k = addit()");
    assert_eq!(seen(&mut s, "SELECT k, x::text FROM v"), "5|(1,2,)");
}

#[test]
fn the_version_is_a_reserved_option() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int)");
    let options = "SELECT regexp_replace(attoptions::text, '=\\d+', '=N') FROM pg_attribute WHERE attrelid = 't'::regclass AND attnum = 1";
    let before = seen(&mut s, NEWEST);
    execute(&mut s, "ALTER TABLE t ALTER COLUMN a SET (pg_attver = 7, n_distinct = 5)");
    assert_eq!(seen(&mut s, options), "{pg_attver=N,n_distinct=5}");
    execute(&mut s, "ALTER TABLE t ALTER COLUMN a RESET (pg_attver, n_distinct)");
    assert_eq!(seen(&mut s, options), "{pg_attver=N}");
    assert_eq!(seen(&mut s, NEWEST), before);
    execute(&mut s, "UPDATE pg_attribute SET attoptions = NULL WHERE attrelid = 't'::regclass AND attnum = 1");
    assert_eq!(seen(&mut s, "SELECT attoptions IS NULL FROM pg_attribute WHERE attrelid = 't'::regclass AND attnum = 1"), "t");
    assert_eq!(
        seen(&mut s, "SELECT binary_upgrade_set_next_attribute_versions('{0/1}')"),
        "55P02 function can only be called when server is in binary upgrade mode"
    );
}

/// No version is given twice in a file: not after its newest owner is gone, a rollback, a reopen or an export.
#[test]
fn versions_of_a_file_never_go_back() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("a.pga");
    let newest = |s: &mut pgarbor::Session| seen(s, NEWEST).parse::<u64>().expect("version");
    let db = Database::create(&path, OpenOptions::default()).expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE kept (a int); CREATE TABLE t (a int); ALTER TABLE t ALTER a TYPE int8; ALTER TABLE t ALTER a TYPE int");
    let last = newest(&mut s);
    execute(&mut s, "DROP TABLE t");
    drop((s, db));
    let db = Database::open(&path, OpenOptions::default()).expect("open");
    let mut s = session(&db, "main");
    assert!(newest(&mut s) < last);
    execute(&mut s, "CREATE TABLE t (a int)");
    let next = newest(&mut s);
    assert!(next > last, "{next} after {last}");
    let copy = dir.path().join("b.pga");
    execute(&mut s, "DROP TABLE t");
    db.export_branch("main", &copy, &pgarbor_branches::DetachOptions::default()).expect("export");
    let exported = Database::open(&copy, OpenOptions::default()).expect("open the copy");
    let mut s = session(&exported, "main");
    execute(&mut s, "CREATE TABLE t (a int)");
    assert!(newest(&mut s) > next);
}

#[test]
fn only_a_file_with_versioned_values_requires_the_feature() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("a.pga");
    let db = Database::create(&path, OpenOptions::default()).expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE t AS (a int); CREATE TABLE r (k int, v t); INSERT INTO r VALUES (1, NULL)");
    assert_eq!(feature_flags(&path) & COMPOSITE_VERSIONS, 0);
    execute(&mut s, "INSERT INTO r VALUES (2, ROW(1))");
    assert_ne!(feature_flags(&path) & COMPOSITE_VERSIONS, 0);
}

/// `tests/fixtures/composite-values-4770b7f9.pga` was written by the build of commit 4770b7f9, whose values say
/// nothing about their type. PostgreSQL is not involved: the values are what was inserted, less what was dropped.
#[test]
fn values_written_before_versions_are_read_and_get_one_when_written_again() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("old.pga");
    std::fs::copy(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/composite-values-4770b7f9.pga"), &path).expect("copy");
    let db = Database::open(&path, OpenOptions::default()).expect("open");
    let mut s = session(&db, "main");
    let all = "SELECT string_agg(k || v::text || coalesce(w::text, ''), ' ' ORDER BY k) FROM t";
    assert_eq!(seen(&mut s, all), r#"1(x,){"(y,)"} 2(z,) 3(q,"\\x01"){"(r,\"\\\\x02\")"}"#);
    assert_eq!(seen(&mut s, r"SELECT k FROM t WHERE v = ROW('q', '\x01'::bytea)::c"), "3");
    assert_eq!(feature_flags(&path) & COMPOSITE_VERSIONS, 0);
    execute(&mut s, "ALTER TYPE c ADD ATTRIBUTE n int; UPDATE t SET v.n = 5 WHERE k = 1");
    assert_eq!(seen(&mut s, all), r#"1(x,,5){"(y,,)"} 2(z,,) 3(q,"\\x01",){"(r,\"\\\\x02\",)"}"#);
    assert_ne!(feature_flags(&path) & COMPOSITE_VERSIONS, 0);
}

/// `tests/fixtures/composite-reshaped-899b.pga` was written by a build from before attribute versions.
fn old_reshaped_file() -> (tempfile::TempDir, Database) {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("old.pga");
    std::fs::copy(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/composite-reshaped-899b.pga"), &path).expect("copy");
    let db = Database::open(&path, OpenOptions::default()).expect("open");
    (dir, db)
}

#[test]
fn old_values_follow_attributes_added_and_dropped_in_one_statement() {
    let (_dir, db) = old_reshaped_file();
    let mut s = session(&db, "main");
    execute(&mut s, "ALTER TYPE a1 ADD ATTRIBUTE c int, DROP ATTRIBUTE a");
    assert_eq!(seen(&mut s, "SELECT v::text || (v).b || coalesce((v).c::text, 'NULL') FROM h1"), "(3,)3NULL");
    execute(&mut s, "ALTER TYPE a2 DROP ATTRIBUTE a, ADD ATTRIBUTE c text");
    assert_eq!(seen(&mut s, "SELECT v::text FROM h2"), "(3,)");
    execute(&mut s, "ALTER TABLE tb ADD COLUMN c int, DROP COLUMN a");
    assert_eq!(seen(&mut s, "SELECT v::text FROM htb"), "(3,)");
}

#[test]
fn a_row_goes_into_a_variable_that_holds_none_after_its_type_changed() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE t AS (a int, b text); CREATE TYPE u AS (a int, b int)");
    execute(&mut s, "CREATE FUNCTION f() RETURNS text LANGUAGE plpgsql AS $$ DECLARE v t; w t; BEGIN v := row(1,'x'); EXECUTE 'ALTER TYPE t ADD ATTRIBUTE e int'; w := v; RETURN w::text; END $$");
    assert_eq!(seen(&mut s, "SELECT f()"), "(1,x,)");
    execute(&mut s, "CREATE FUNCTION g() RETURNS text LANGUAGE plpgsql AS $$ DECLARE v u; n u; BEGIN v := row(1,2); EXECUTE 'ALTER TYPE u DROP ATTRIBUTE a'; n := v; RETURN n::text; END $$");
    assert_eq!(seen(&mut s, "SELECT g()"), "(2)");
}

#[test]
fn an_old_value_seen_as_a_record_has_the_attributes_added_since() {
    let (_dir, db) = old_reshaped_file();
    let mut s = session(&db, "main");
    execute(&mut s, "ALTER TYPE m ADD ATTRIBUTE c int");
    assert_eq!(seen(&mut s, "SELECT max(v)::text || min(v)::text FROM hm"), "(300,2,)(1,2,)");
    assert_eq!(seen(&mut s, "SELECT to_jsonb(max(v)) ? 'f3' OR to_jsonb(max(v)) ? 'c' FROM hm"), "t");
    execute(&mut s, "CREATE FUNCTION f() RETURNS text LANGUAGE plpgsql AS $$ DECLARE r record; BEGIN SELECT max(v) INTO r FROM hm; RETURN r::text; END $$");
    assert_eq!(seen(&mut s, "SELECT f()"), r#"("(300,2,)")"#);
}

#[test]
fn an_attribute_added_after_a_value_was_made_is_null_in_it() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE t AS (a int, b int); CREATE TABLE h (v t); INSERT INTO h VALUES (ROW(1, 2))");
    execute(&mut s, "ALTER TYPE t ADD ATTRIBUTE c int");
    assert_eq!(seen(&mut s, "SELECT (v IS NULL)::text || (v IS NOT NULL)::text || v::text FROM h"), "falsefalse(1,2,)");
}

#[test]
fn a_version_written_by_hand_is_not_counted_past_and_cannot_be_reset() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE x (x int); ALTER TABLE x ALTER COLUMN x RESET (pg_attver = 1)");
    execute(&mut s, "CREATE TYPE ct AS (a int)");
    execute(&mut s, "UPDATE pg_attribute SET attoptions = '{pg_attver=18446744073709551615}' WHERE attrelid = 'ct'::regclass");
    assert_eq!(seen(&mut s, "ALTER TYPE ct ALTER ATTRIBUTE a TYPE bigint"), "XX000 version of attribute is not increasing");
    execute(&mut s, "CREATE TYPE after AS (a int); ALTER TYPE after ALTER ATTRIBUTE a TYPE bigint");
}
