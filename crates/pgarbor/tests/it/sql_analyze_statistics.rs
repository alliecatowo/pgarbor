//! ANALYZE statistics are stored in the file and are private to the branch that collected them.
use crate::support;
use pgarbor::{Database, OpenOptions, Session};
use pgarbor_types::Datum;
use support::*;

const STATS: &str = "SELECT attname, null_frac, n_distinct FROM pg_stats WHERE tablename = 't' ORDER BY attname";
const SIZE: &str = "SELECT reltuples, relpages FROM pg_class WHERE relname = 't'";

#[test]
fn statistics_survive_reopen_and_stay_on_their_branch() {
    let dir = std::env::temp_dir().join(format!("pgarbor-analyze-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("db.pga");
    let db = Database::create(&path, OpenOptions::default()).unwrap();
    let mut main = session(&db, "main");
    seed(&mut main);
    db.create_branch("child", "main").unwrap();

    execute(&mut main, "ANALYZE t");
    let stats = rows(&mut main, STATS);
    let size = rows(&mut main, SIZE);
    assert!(!stats.is_empty());
    assert!(rows(&mut session(&db, "child"), STATS).is_empty());

    execute(&mut session(&db, "child"), "INSERT INTO t VALUES (3)");
    execute(&mut session(&db, "child"), "ANALYZE t");
    assert_ne!(rows(&mut session(&db, "child"), SIZE), size);
    assert_eq!(rows(&mut main, SIZE), size);
    assert_eq!(rows(&mut main, STATS), stats);

    drop(main);
    db.close().unwrap();
    drop(db);
    let db = Database::open(&path, OpenOptions::default()).unwrap();
    assert_eq!(rows(&mut session(&db, "main"), STATS), stats);
    assert_eq!(rows(&mut session(&db, "main"), SIZE), size);
    db.close().unwrap();
    drop(db);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Index expressions run as the table's owner under `pg_catalog, pg_temp`, whoever runs the command
/// (PG `do_analyze_rel`, `index_build`): a superuser's ANALYZE must not lend its rights to them.
#[test]
fn index_expressions_run_as_the_table_owner() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE idx_owner",
        "CREATE FUNCTION who(int) RETURNS text LANGUAGE plpgsql IMMUTABLE AS \
         $$BEGIN RETURN current_user || '/' || current_setting('search_path'); END$$",
        "CREATE TABLE owned (a int)",
        "INSERT INTO owned VALUES (1), (1)",
        "ALTER TABLE owned OWNER TO idx_owner",
        "CREATE INDEX owned_who ON owned (who(a))",
        "ANALYZE owned",
    ] {
        execute(&mut s, sql);
    }
    let seen = "SELECT most_common_vals::text = '{\"idx_owner/pg_catalog, pg_temp\"}' FROM pg_stats WHERE tablename = 'owned_who'";
    assert_eq!(rows(&mut s, seen), [[Datum::Bool(true)]]);
    assert_eq!(rows(&mut s, "SELECT current_user = session_user"), [[Datum::Bool(true)]]);
}

/// `relname relpages reltuples` of every relation whose name starts with `prefix`.
fn sizes(s: &mut Session, prefix: &str) -> String {
    let sql = format!(
        "SELECT relname || ' ' || relpages || ' ' || reltuples FROM pg_class WHERE starts_with(relname, '{prefix}') ORDER BY relname"
    );
    let names = rows(s, &sql).into_iter().flatten().map(|d| match d {
        Datum::Text(t) => t.to_string(),
        other => panic!("text expected: {other:?}"),
    });
    names.collect::<Vec<_>>().join(", ")
}

/// Values recorded from PostgreSQL 18.6 with `autovacuum = off`.
#[test]
fn commands_with_new_storage_change_the_recorded_sizes() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for (sql, expected) in [
        ("CREATE TABLE sz (a int)", "sz 0 -1"),
        ("CREATE INDEX sz_e ON sz (a)", "sz 0 -1, sz_e 1 0"),
        ("INSERT INTO sz SELECT generate_series(1, 1000)", "sz 0 -1, sz_e 1 0"),
        ("CREATE INDEX sz_p ON sz (a) WHERE a <= 10", "sz 0 -1, sz_e 1 0, sz_p 2 10"),
        ("REINDEX TABLE sz", "sz 0 -1, sz_e 5 1000, sz_p 2 10"),
        ("ANALYZE sz", "sz 5 1000, sz_e 5 1000, sz_p 2 10"),
        ("TRUNCATE sz", "sz 0 -1, sz_e 0 -1, sz_p 0 -1"),
        ("REINDEX TABLE sz", "sz 0 -1, sz_e 0 -1, sz_p 0 -1"),
        ("INSERT INTO sz SELECT generate_series(1, 500)", "sz 0 -1, sz_e 0 -1, sz_p 0 -1"),
        ("CLUSTER sz USING sz_e", "sz 3 500, sz_e 4 500, sz_p 2 10"),
        ("ALTER TABLE sz ALTER a TYPE bigint", "sz 0 -1, sz_e 4 500, sz_p 2 10"),
        ("DELETE FROM sz", "sz 0 -1, sz_e 4 500, sz_p 2 10"),
        ("VACUUM FULL sz", "sz 0 0, sz_e 0 -1, sz_p 0 -1"),
    ] {
        execute(&mut s, sql);
        assert_eq!(sizes(&mut s, "sz"), expected, "after {sql}");
    }

    execute(&mut s, "CREATE TABLE em (a int)");
    execute(&mut s, "ALTER TABLE em ADD COLUMN id serial PRIMARY KEY");
    assert_eq!(sizes(&mut s, "em_pkey"), "em_pkey 0 -1");

    execute(&mut s, "CREATE MATERIALIZED VIEW mw AS SELECT g AS a FROM generate_series(1, 100) g");
    execute(&mut s, "CREATE UNIQUE INDEX mw_i ON mw (a)");
    execute(&mut s, "ANALYZE mw");
    execute(&mut s, "REFRESH MATERIALIZED VIEW CONCURRENTLY mw");
    assert_eq!(sizes(&mut s, "mw"), "mw 1 100, mw_i 2 100");
    execute(&mut s, "REFRESH MATERIALIZED VIEW mw");
    assert_eq!(sizes(&mut s, "mw"), "mw 0 -1, mw_i 2 100");
    execute(&mut s, "REFRESH MATERIALIZED VIEW mw WITH NO DATA");
    assert_eq!(sizes(&mut s, "mw"), "mw 0 -1, mw_i 0 -1");

    execute(&mut s, "CREATE TABLE pz (a int) PARTITION BY RANGE (a)");
    execute(&mut s, "CREATE TABLE pz1 PARTITION OF pz FOR VALUES FROM (0) TO (100)");
    execute(&mut s, "INSERT INTO pz SELECT generate_series(1, 50)");
    execute(&mut s, "ANALYZE pz");
    execute(&mut s, "CREATE INDEX pz_a ON pz (a)");
    assert_eq!(sizes(&mut s, "pz"), "pz -1 50, pz1 1 50, pz1_a_idx 2 50, pz_a 0 0");
    execute(&mut s, "TRUNCATE pz");
    assert_eq!(sizes(&mut s, "pz"), "pz -1 50, pz1 0 -1, pz1_a_idx 0 -1, pz_a 0 0");
}

/// VACUUM FULL counts every entry of a rebuilt partial index that is not a B-tree, also past the
/// sample its widths come from. Values recorded from PostgreSQL 18.6.
#[test]
fn vacuum_full_counts_partial_index_entries_past_the_sample() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE pe (a int)",
        "INSERT INTO pe SELECT generate_series(1, 70000)",
        "CREATE INDEX pe_many ON pe USING hash (a) WHERE a > 25000",
        "CREATE INDEX pe_one ON pe USING hash (a) WHERE a = 69999",
        "VACUUM FULL pe",
    ] {
        execute(&mut s, sql);
    }
    let counts = "SELECT string_agg(reltuples::text, ' ' ORDER BY relname) FROM pg_class WHERE starts_with(relname, 'pe')";
    assert_eq!(rows(&mut s, counts), [[Datum::Text("70000 45000 1".into())]]);
}

/// A rolled back TRUNCATE keeps the sizes, like the rows.
#[test]
fn truncate_sizes_follow_the_transaction() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in ["CREATE TABLE sz (a int)", "INSERT INTO sz SELECT generate_series(1, 1000)", "ANALYZE sz", "BEGIN", "TRUNCATE sz"] {
        execute(&mut s, sql);
    }
    assert_eq!(sizes(&mut s, "sz"), "sz 0 -1");
    execute(&mut s, "ROLLBACK");
    assert_eq!(sizes(&mut s, "sz"), "sz 5 1000");
}

/// PostgreSQL 18.6 resets the indexes of a table that was never counted too.
#[test]
fn truncate_resets_the_indexes_of_an_unanalyzed_table() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE nv (a int PRIMARY KEY)");
    execute(&mut s, "CREATE INDEX nv_h ON nv (a)");
    assert_eq!(sizes(&mut s, "nv"), "nv 0 -1, nv_h 1 0, nv_pkey 1 0");
    execute(&mut s, "BEGIN");
    execute(&mut s, "TRUNCATE nv");
    assert_eq!(sizes(&mut s, "nv"), "nv 0 -1, nv_h 0 -1, nv_pkey 0 -1");
    execute(&mut s, "ROLLBACK");
    assert_eq!(sizes(&mut s, "nv"), "nv 0 -1, nv_h 1 0, nv_pkey 1 0");
    execute(&mut s, "TRUNCATE nv");
    assert_eq!(sizes(&mut s, "nv"), "nv 0 -1, nv_h 0 -1, nv_pkey 0 -1");
}

/// VACUUM counts what a partial index in the order of a user function still holds, as for any btree.
/// Values recorded from PostgreSQL 18.6 with `autovacuum = off`.
#[test]
fn vacuum_counts_a_partial_compared_index() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE FUNCTION cv_cmp(int, int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT btint4cmp($2, $1)'",
        "CREATE OPERATOR CLASS cv_ops FOR TYPE int USING btree AS OPERATOR 3 =, FUNCTION 1 cv_cmp(int, int)",
        "CREATE TABLE cv (a int)",
        "INSERT INTO cv SELECT generate_series(1, 1000)",
        "CREATE INDEX cv_b ON cv (a) WHERE a <= 800",
        "CREATE INDEX cv_c ON cv (a cv_ops) WHERE a <= 800",
    ] {
        execute(&mut s, sql);
    }
    let counts = "SELECT reltuples FROM pg_class WHERE starts_with(relname, 'cv_') ORDER BY relname";
    let both = |n: f32| [[Datum::Float4(n)], [Datum::Float4(n)]];
    assert_eq!(rows(&mut s, counts), both(800.0));
    for (delete, expected) in [
        ("DELETE FROM cv WHERE a > 300", 300.0),
        ("DELETE FROM cv", 0.0),
    ] {
        execute(&mut s, delete);
        execute(&mut s, "VACUUM (INDEX_CLEANUP ON) cv");
        assert_eq!(rows(&mut s, counts), both(expected), "after {delete}");
    }
}
